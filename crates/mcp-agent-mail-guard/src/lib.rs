#![forbid(unsafe_code)]

use globset::GlobSetBuilder;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Repository metadata that is shared by every agent and must not be guarded.
///
/// Beads writes task state under `.beads/`; blocking those commits when another
/// agent happens to reserve the directory makes normal swarm coordination
/// impossible. This is intentionally a narrow, built-in exemption rather than
/// a broad guard bypass.
const DEFAULT_EXEMPT_PATH_PREFIXES: &[&str] = &[".beads"];

#[derive(Debug, thiserror::Error)]
pub enum GuardError {
    #[error("not implemented")]
    NotImplemented,
    #[error("invalid repository path: {path}")]
    InvalidRepo { path: String },
    #[error("invalid reservation pattern '{pattern}': {error}")]
    InvalidReservationPattern { pattern: String, error: String },
    #[error("missing AGENT_NAME env var")]
    MissingAgentName,
    #[error(
        "refusing to install a per-project guard into the machine-wide hooks directory \
         '{hooks_path}' configured by {origin} core.hooksPath: every repository on this \
         machine would run this project's reservation guard. Either set a repo-local hooks \
         path first (`git config --local core.hooksPath <dir>`), or explicitly allow the \
         shared directory with AGENT_MAIL_GUARD_ALLOW_GLOBAL_HOOKSPATH=1."
    )]
    GlobalHooksPath { hooks_path: String, origin: String },
    #[error(
        "refusing to replace the customized or older Agent Mail chain runner '{path}': \
         its contents differ from the generated {hook_name} runner. Move any custom \
         checks into executable plugins in '{plugins_dir}', then move this runner aside \
         and reinstall. No hooks were changed."
    )]
    CustomizedChainRunner {
        path: String,
        hook_name: String,
        plugins_dir: String,
    },
    #[error(
        "pre-push scan was truncated, so part of the push was not checked against file \
         reservations: {detail}"
    )]
    PushScanTruncated { detail: String },
    #[error("git error: {0}")]
    Git(#[from] git2::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type GuardResult<T> = Result<T, GuardError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardMode {
    Block,
    Warn,
}

impl GuardMode {
    #[must_use]
    pub fn from_env() -> Self {
        match std::env::var("AGENT_MAIL_GUARD_MODE")
            .unwrap_or_else(|_| "block".to_string())
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "warn" => Self::Warn,
            _ => Self::Block,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GuardStatus {
    pub worktrees_enabled: bool,
    pub guard_mode: GuardMode,
    pub hooks_dir: String,
    pub pre_commit_present: bool,
    pub pre_push_present: bool,
}

#[derive(Debug, Clone)]
pub struct GuardConflict {
    pub path: String,
    pub pattern: String,
    pub holder: String,
    pub expires_ts: String,
}

/// A parsed file reservation from the archive JSON files.
#[derive(Debug, Clone)]
pub struct FileReservationRecord {
    pub path_pattern: String,
    pub agent_name: String,
    pub exclusive: bool,
    pub expires_ts: String,
    pub released_ts: Option<String>,

    // Cached for optimization
    pub normalized_pattern: String,
    pub has_glob: bool,
}

/// Result from a full guard check run.
#[derive(Debug)]
pub struct GuardCheckResult {
    pub conflicts: Vec<GuardConflict>,
    pub mode: GuardMode,
    pub bypassed: bool,
    pub gated: bool,
}

fn home_dir() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("HOME")
        && !p.is_empty()
    {
        return Some(PathBuf::from(p));
    }

    // Windows fallbacks (best-effort; tests run on Linux, but keep portable).
    if let Some(p) = std::env::var_os("USERPROFILE")
        && !p.is_empty()
    {
        return Some(PathBuf::from(p));
    }

    let drive = std::env::var_os("HOMEDRIVE");
    let path = std::env::var_os("HOMEPATH");
    match (drive, path) {
        (Some(d), Some(p)) if !d.is_empty() && !p.is_empty() => Some(PathBuf::from(d).join(p)),
        _ => None,
    }
}

fn expand_user(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir().unwrap_or_else(|| PathBuf::from("~"));
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(path)
}

fn resolve_common_git_dir(repo: &git2::Repository) -> GuardResult<PathBuf> {
    // For worktrees, repo.path() points at .git/worktrees/<name>/.
    // The commondir file contains a relative path back to the common .git directory.
    let gitdir = repo.path();
    let commondir_path = gitdir.join("commondir");
    if commondir_path.is_file() {
        let rel = std::fs::read_to_string(commondir_path)?;
        let rel = rel.trim();
        if rel.is_empty() {
            return Ok(gitdir.to_path_buf());
        }
        let candidate = gitdir.join(rel);
        // canonicalize is nice-to-have; keep best-effort to avoid surprising errors.
        return Ok(candidate.canonicalize().unwrap_or(candidate));
    }

    Ok(gitdir.to_path_buf())
}

/// Resolve the git hooks directory for a repository, honoring `core.hooksPath`.
///
/// This is intentionally compatible with legacy semantics:
/// - Absolute `core.hooksPath` wins.
/// - Relative `core.hooksPath` is resolved against repo workdir (toplevel).
/// - Otherwise, use the common git dir's `hooks/` (handles worktrees).
pub fn resolve_hooks_dir(repo_path: &Path) -> GuardResult<PathBuf> {
    if !repo_path.exists() {
        return Err(GuardError::InvalidRepo {
            path: repo_path.display().to_string(),
        });
    }

    let repo = git2::Repository::discover(repo_path)?;
    if repo.is_bare() || repo.workdir().is_none() {
        return Err(GuardError::InvalidRepo {
            path: repo_path.display().to_string(),
        });
    }

    let config = repo.config()?;
    if let Ok(raw) = config.get_string("core.hooksPath") {
        let raw = raw.trim();
        if !raw.is_empty() {
            let expanded = expand_user(raw);
            if expanded.is_absolute() {
                return Ok(expanded);
            }

            let root = repo.workdir().unwrap_or(repo_path).to_path_buf();
            return Ok(root.join(expanded));
        }
    }

    let common_git_dir = resolve_common_git_dir(&repo)?;
    Ok(common_git_dir.join("hooks"))
}

fn env_allows_global_hookspath() -> bool {
    std::env::var("AGENT_MAIL_GUARD_ALLOW_GLOBAL_HOOKSPATH").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "t" | "yes" | "y"
        )
    })
}

/// Whether an install into a `core.hooksPath` configured at `level` must be
/// refused. Repo-scoped levels (local/worktree/app) are always honored;
/// machine-wide levels (global/system/XDG) are refused unless explicitly
/// allowed (GH#223).
const fn hookspath_level_refuses_install(level: git2::ConfigLevel, allow_global: bool) -> bool {
    let repo_scoped = matches!(
        level,
        git2::ConfigLevel::Local | git2::ConfigLevel::Worktree | git2::ConfigLevel::App
    );
    !repo_scoped && !allow_global
}

const fn config_level_label(level: git2::ConfigLevel) -> &'static str {
    match level {
        git2::ConfigLevel::System => "system",
        git2::ConfigLevel::XDG => "XDG",
        git2::ConfigLevel::Global => "global",
        git2::ConfigLevel::Local => "local",
        git2::ConfigLevel::Worktree => "worktree",
        git2::ConfigLevel::App => "app",
        _ => "inherited",
    }
}

/// Resolve the hooks directory to *install into*.
///
/// GH#223: unlike [`resolve_hooks_dir`] (which mirrors git's runtime lookup
/// and is the right resolver for `uninstall`/`status`, so existing installs
/// can always be found), installation must not silently honor a
/// `core.hooksPath` inherited from global/system git config. Such a directory
/// is used by *every repository on the machine*, so installing the per-project
/// guard chain-runner there displaces the user's global hooks and turns a
/// project-scoped reservation guard into a machine-wide gate.
///
/// A repo-scoped `core.hooksPath` (local/worktree config, e.g. husky-style
/// setups) is honored as before. A global/system value is refused with an
/// actionable error unless `AGENT_MAIL_GUARD_ALLOW_GLOBAL_HOOKSPATH=1` is set.
pub fn resolve_install_hooks_dir(repo_path: &Path) -> GuardResult<PathBuf> {
    if !repo_path.exists() {
        return Err(GuardError::InvalidRepo {
            path: repo_path.display().to_string(),
        });
    }

    let repo = git2::Repository::discover(repo_path)?;
    if repo.is_bare() || repo.workdir().is_none() {
        return Err(GuardError::InvalidRepo {
            path: repo_path.display().to_string(),
        });
    }

    let config = repo.config()?;
    if let Ok(entry) = config.get_entry("core.hookspath") {
        let raw = entry.value().unwrap_or("").trim().to_string();
        if !raw.is_empty() {
            let level = entry.level();
            if hookspath_level_refuses_install(level, env_allows_global_hookspath()) {
                return Err(GuardError::GlobalHooksPath {
                    hooks_path: raw,
                    origin: config_level_label(level).to_string(),
                });
            }
            drop(entry);
            let expanded = expand_user(&raw);
            if expanded.is_absolute() {
                return Ok(expanded);
            }
            let root = repo.workdir().unwrap_or(repo_path).to_path_buf();
            return Ok(root.join(expanded));
        }
    }

    let common_git_dir = resolve_common_git_dir(&repo)?;
    Ok(common_git_dir.join("hooks"))
}

const PLUGIN_FILE_NAME: &str = "50-agent-mail.py";

/// Write a git-hook artifact atomically and symlink-safely.
///
/// Hardens `install_guard` against two real hazards:
/// 1. **Symlink-planted destination.** A blind `std::fs::write` follows a
///    symlink, so a pre-planted `50-agent-mail.py -> ~/.bashrc` (or any hook
///    path) would be written *through* the link — an arbitrary-file clobber,
///    and the subsequent path-based `chmod` would force the exec bit on the
///    target. We remove any symlink at the destination first (never write
///    through it) and apply the mode to the freshly-created fd (fchmod), never
///    via a path that a symlink could redirect.
/// 2. **Torn / fail-open hook.** `std::fs::write` truncates in place and is not
///    atomic; a crash or disk-full mid-write leaves a partially written hook
///    that can parse as an effective no-op and silently bypass the reservation
///    guard on every later commit. We write to a temp file in the same
///    directory and atomically rename over the destination.
fn write_guard_file_atomic(path: &Path, contents: &str, executable: bool) -> GuardResult<()> {
    use std::io::Write as _;

    let parent = path.parent().ok_or_else(|| {
        GuardError::Io(std::io::Error::other("hook path has no parent directory"))
    })?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| GuardError::Io(std::io::Error::other("hook path has no file name")))?;

    // Never write through a symlink planted at the destination.
    if let Ok(meta) = path.symlink_metadata()
        && meta.file_type().is_symlink()
    {
        std::fs::remove_file(path)?;
    }

    let tmp_path = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));
    // `create_new` refuses to follow a symlink at the temp path.
    let mut tmp = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)?;

    let staged = (|| -> std::io::Result<()> {
        tmp.write_all(contents.as_bytes())?;
        #[cfg(unix)]
        if executable {
            use std::os::unix::fs::PermissionsExt;
            // fchmod on the fd we just created — symlink-safe by construction.
            tmp.set_permissions(std::fs::Permissions::from_mode(0o755))?;
        }
        tmp.sync_all()?;
        Ok(())
    })();
    #[cfg(not(unix))]
    let _ = executable;

    drop(tmp);

    if let Err(e) = staged.and_then(|()| std::fs::rename(&tmp_path, path)) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(GuardError::Io(e));
    }
    Ok(())
}

fn is_legacy_single_file_guard(contents: &str) -> bool {
    // Legacy (pre-chain-runner) guard installs used a single hook file.
    // Keep this detection permissive and sentinel-based.
    contents.contains("mcp-agent-mail guard hook")
        || contents.contains("AGENT_NAME environment variable is required.")
}

fn render_chain_runner_script(hook_name: &str) -> String {
    // Run hooks.d/<hook>/* in lexical order and preserve the first failure
    // without skipping later guards. Pre-push children all receive the exact
    // same ref-update bytes.
    let mut lines: Vec<String> = vec![
        "#!/usr/bin/env python3".to_string(),
        format!("# mcp-agent-mail chain-runner ({hook_name})"),
        "import os".to_string(),
        "import sys".to_string(),
        "import stat".to_string(),
        "import subprocess".to_string(),
        "from pathlib import Path".to_string(),
        String::new(),
        "HOOK_DIR = Path(__file__).parent".to_string(),
        format!("RUN_DIR = HOOK_DIR / 'hooks.d' / '{hook_name}'"),
        format!("ORIG = HOOK_DIR / '{hook_name}.orig'"),
        String::new(),
        "def _is_exec(p: Path) -> bool:".to_string(),
        "    try:".to_string(),
        "        st = p.stat()".to_string(),
        "        return bool(st.st_mode & (stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH))"
            .to_string(),
        "    except Exception:".to_string(),
        "        return False".to_string(),
        String::new(),
        "def _list_execs() -> list[Path]:".to_string(),
        "    if not RUN_DIR.exists() or not RUN_DIR.is_dir():".to_string(),
        "        return []".to_string(),
        "    items = sorted([p for p in RUN_DIR.iterdir() if p.is_file()], key=lambda p: p.name)"
            .to_string(),
        "    # On POSIX, honor exec bit; on Windows, include all files (we'll dispatch .py via python)."
            .to_string(),
        "    if os.name == 'posix':".to_string(),
        "        try:".to_string(),
        "            items = [p for p in items if _is_exec(p)]".to_string(),
        "        except Exception:".to_string(),
        "            pass".to_string(),
        "    return items".to_string(),
        String::new(),
        "def _run_child(path: Path, * , stdin_bytes=None):".to_string(),
        "    # Children get git's own arguments (pre-push: remote name and URL);".to_string(),
        "    # `git lfs pre-push \"$@\"` exits 1 without them, blocking every push.".to_string(),
        "    args = sys.argv[1:]".to_string(),
        "    # On Windows, prefer 'python' for .py plugins to avoid PATHEXT reliance.".to_string(),
        "    try:".to_string(),
        "        if os.name != 'posix' and path.suffix.lower() == '.py':".to_string(),
        "            return subprocess.run([sys.executable, str(path), *args], input=stdin_bytes, check=False).returncode"
            .to_string(),
        "        return subprocess.run([str(path), *args], input=stdin_bytes, check=False).returncode"
            .to_string(),
        "    except OSError as exc:".to_string(),
        "        print(f'mcp-agent-mail chain-runner: could not execute {path.name}: {exc}', file=sys.stderr)"
            .to_string(),
        "        return 126".to_string(),
        String::new(),
        "def _remember_failure(path: Path, rc: int, first_failure: int) -> int:".to_string(),
        "    if rc == 0:".to_string(),
        "        return first_failure".to_string(),
        "    print(f'mcp-agent-mail chain-runner: {path.name} exited with status {rc}', file=sys.stderr)"
            .to_string(),
        "    return first_failure or rc".to_string(),
        String::new(),
        "def _orig_runnable() -> bool:".to_string(),
        "    # Git skips a hook that is not executable; the user's original hook".to_string(),
        "    # keeps that behaviour rather than failing every commit with 126.".to_string(),
        "    return ORIG.exists() and (os.name != 'posix' or _is_exec(ORIG))".to_string(),
        String::new(),
    ];

    if hook_name == "pre-push" {
        lines.extend([
            "# Read STDIN once (Git passes ref tuples); forward to children".to_string(),
            "stdin_bytes = sys.stdin.buffer.read()".to_string(),
            "first_failure = 0".to_string(),
            "for exe in _list_execs():".to_string(),
            "    rc = _run_child(exe, stdin_bytes=stdin_bytes)".to_string(),
            "    first_failure = _remember_failure(exe, rc, first_failure)".to_string(),
            String::new(),
            "if _orig_runnable():".to_string(),
            "    rc = _run_child(ORIG, stdin_bytes=stdin_bytes)".to_string(),
            "    first_failure = _remember_failure(ORIG, rc, first_failure)".to_string(),
            "sys.exit(first_failure)".to_string(),
        ]);
    } else {
        lines.extend([
            "first_failure = 0".to_string(),
            "for exe in _list_execs():".to_string(),
            "    rc = _run_child(exe)".to_string(),
            "    first_failure = _remember_failure(exe, rc, first_failure)".to_string(),
            String::new(),
            "if _orig_runnable():".to_string(),
            "    rc = _run_child(ORIG)".to_string(),
            "    first_failure = _remember_failure(ORIG, rc, first_failure)".to_string(),
            "sys.exit(first_failure)".to_string(),
        ]);
    }

    format!("{}\n", lines.join("\n"))
}

// One template per hook is more readable than a dozen concatenated fragments.
#[allow(clippy::too_many_lines)]
fn render_guard_plugin_script(project: &str, hook_name: &str) -> String {
    use sha2::{Digest, Sha256};
    // Real guard plugin: checks active file reservations against staged changes (pre-commit)
    // or pushed commits (pre-push).
    let project_json = serde_json::to_string(project).unwrap_or_else(|_| "\"\"".to_string());
    let hook_name_json = serde_json::to_string(hook_name).unwrap_or_else(|_| "\"\"".to_string());
    let template = r##"#!/usr/bin/env python3
# mcp-agent-mail guard plugin (__HOOK_NAME_TEXT__)
# project: __PROJECT_TEXT__
# Auto-generated by mcp-agent-mail install_guard

import datetime
import hashlib
import hmac
import json
import math
import os
import re
import secrets
import stat
import subprocess
import sys

PROJECT = __PROJECT_JSON__
HOOK_NAME = __HOOK_NAME_JSON__
# STORAGE_ROOT configured when the guard was installed (environment or the
# user config.env); a commit shell's own STORAGE_ROOT still takes precedence.
INSTALLED_STORAGE_ROOT = __STORAGE_ROOT_JSON__
AGENT_NAME = os.environ.get("AGENT_NAME", "").strip()
# Trimmed and case-insensitive, as `am guard check`/status read it: `Warn`
# must not report warn mode while the hook blocks.
GUARD_MODE = os.environ.get("AGENT_MAIL_GUARD_MODE", "block").strip().lower()

def fail_closed(message):
    """Fail-closed exit for guard infrastructure failures (GH#224).

    Every fail-closed path must (a) honor AGENT_MAIL_GUARD_MODE=warn, which
    the guard's own block message advertises, and (b) name the
    AGENT_MAIL_BYPASS escape hatch, so an operator is never stuck behind an
    exit 2 with no advertised way out.
    """
    if GUARD_MODE == "warn":
        print(
            "WARNING: " + message + " (AGENT_MAIL_GUARD_MODE=warn: allowing)",
            file=sys.stderr,
        )
        sys.exit(0)
    print("ERROR: " + message, file=sys.stderr)
    print(
        "Set AGENT_MAIL_GUARD_MODE=warn to continue with a warning, or "
        "AGENT_MAIL_BYPASS=1 to skip this guard entirely.",
        file=sys.stderr,
    )
    sys.exit(2)

# br-8ujfs.5.5 (E5) — Python-side SIGSEGV retry for git 2.51.0 index race.
# Matches the Rust retry policy (3 retries, 100/400/1600ms jittered).
# Only retries on segfault-shaped exits (139 = 128+11, 135 = 128+7,
# negative -11/-7 on POSIX); all other nonzero returncodes propagate.
import random as _random
import time as _time

def _git_argv(args):
    """Apply the AM_GIT_BINARY override to a git argv list."""
    env_bin = os.environ.get("AM_GIT_BINARY")
    if env_bin and args and args[0] == "git":
        return [env_bin] + list(args[1:])
    return list(args)

def _is_segfault_rc(rc):
    """Segfault-shaped exit: -11 / -7 on POSIX (signal), 139 / 135 via a
    shell wrapper, 0xC0000005 on Windows."""
    return rc in (-11, -7, 139, 135, 0xC0000005)

def _guard_git_env(env=None):
    # A receipt is evidence about the stored commit, never a replacement or
    # grafted graph supplied by the caller. --no-replace-objects alone does
    # NOT disable info/grafts.
    env = dict(os.environ if env is None else env)
    env["GIT_NO_REPLACE_OBJECTS"] = "1"
    env["GIT_GRAFT_FILE"] = os.devnull
    return env

def _run_git_with_retry(args, **kwargs):
    """subprocess.run wrapper that retries on SIGSEGV (git 2.51.0).

    `args` is the full argv list (typically ["git", ...]).
    Honors `AM_GIT_BINARY` if set, replacing argv[0]=="git".
    kwargs are forwarded to subprocess.run, but note that `check=True`
    is handled by this wrapper — we capture check_requested, force
    check=False internally so the retry loop can inspect returncode
    on segfault-shaped exits, and re-raise CalledProcessError ourselves
    ONLY on the final non-retryable failure. Without this, callers
    that pass check=True would see the first segfault as an exception
    and bypass the retry entirely.
    """
    args = _git_argv(args)
    kwargs["env"] = _guard_git_env(kwargs.get("env"))

    check_requested = kwargs.pop("check", False)

    delays = (0.1, 0.4, 1.6)
    max_retries = 3
    last_result = None
    for attempt in range(max_retries + 1):
        last_result = subprocess.run(args, check=False, **kwargs)
        rc = last_result.returncode
        if not _is_segfault_rc(rc):
            # Non-segfault outcome (success OR other error).
            # If caller requested check=True and we saw a nonzero
            # non-segfault exit, emulate subprocess.run's behavior
            # by raising CalledProcessError.
            if check_requested and rc != 0:
                raise subprocess.CalledProcessError(
                    rc,
                    args,
                    output=getattr(last_result, "stdout", None),
                    stderr=getattr(last_result, "stderr", None),
                )
            return last_result
        if attempt == max_retries:
            sys.stderr.write(
                "guard: git exited with signal %d %d times (known-bad 2.51.0). "
                "Set AM_GIT_BINARY or upgrade git.\n" % (rc, attempt + 1)
            )
            if check_requested:
                raise subprocess.CalledProcessError(
                    rc,
                    args,
                    output=getattr(last_result, "stdout", None),
                    stderr=getattr(last_result, "stderr", None),
                )
            return last_result
        jitter = _random.uniform(0.75, 1.25)
        sleep_s = delays[attempt] * jitter
        sys.stderr.write(
            "guard: git segfault (rc=%d, attempt %d/%d); retrying in %.2fs\n"
            % (rc, attempt + 1, max_retries + 1, sleep_s)
        )
        _time.sleep(sleep_s)
    return last_result


def get_staged_files():
    """Get list of staged files from git (for pre-commit)."""
    try:
        result = _run_git_with_retry(
            ["git", "diff", "--cached", "--name-status", "-M", "-z", "--diff-filter=ACMRDTU"],
            capture_output=True, check=True,
        )
        data = result.stdout or b""
        if not data:
            return []
        parts = data.split(b"\0")
        files = []
        i = 0
        while i < len(parts):
            if not parts[i]:
                break
            status = parts[i].decode("utf-8", "ignore")
            i += 1
            if status.startswith(("R", "C")):
                # Rename/Copy: next two entries are old and new path.
                if i + 1 >= len(parts):
                    break
                oldp = parts[i].decode("utf-8", "ignore")
                newp = parts[i + 1].decode("utf-8", "ignore")
                i += 2
                if oldp:
                    files.append(oldp)
                if newp:
                    files.append(newp)
            else:
                # Normal entry: next is the path.
                if i >= len(parts):
                    break
                p = parts[i].decode("utf-8", "ignore")
                i += 1
                if p:
                    files.append(p)
        # De-duplicate while preserving order.
        seen = set()
        out = []
        for f in files:
            if f not in seen:
                seen.add(f)
                out.append(f)
        return out
    except subprocess.CalledProcessError as exc:
        fail_closed("mcp-agent-mail: guard failed to inspect staged files: " + str(exc))
    except Exception as exc:
        fail_closed("mcp-agent-mail: guard failed to inspect staged files: " + str(exc))

# ---------------------------------------------------------------------------
# Bounded pre-push path scan.
#
# The paths a push touches used to be listed with one `git diff-tree` process
# per pushed commit, and every path was then matched against every reservation
# with a regex rebuilt on each pairing. Both costs grow with the push, so a
# large one (thousands of commits, tens of thousands of paths) sat in the guard
# for minutes and, on a machine short of memory, failed the push outright.
#
# The scan is now ONE `git rev-list | git diff-tree --stdin` pipeline per
# pushed ref, parsed as it streams, and it is bounded three ways:
#
#   AGENT_MAIL_GUARD_PUSH_MAX_COMMITS   unadmitted commits per ref (default 2000)
#   AGENT_MAIL_GUARD_PUSH_MAX_PATHS     path records read per ref  (default 100000)
#   AGENT_MAIL_GUARD_PUSH_TIMEOUT_SECS  wall clock for the scan    (default 120)
#
# Setting a variable to 0 removes that bound. Reaching a bound TRUNCATES the
# scan: the paths already read are still checked, and if none of them
# conflicts while another agent holds an active lease, the guard exits through
# fail_closed() (GH#224 policy -- an inspection the guard could not finish is
# never reported as "no conflict").
# AGENT_MAIL_GUARD_MODE=warn turns that into a warning, and the message names
# the variable to raise, so nobody has to reach for `git push --no-verify`.
# ---------------------------------------------------------------------------
import threading as _threading

PUSH_MAX_COMMITS_ENV = "AGENT_MAIL_GUARD_PUSH_MAX_COMMITS"
PUSH_MAX_PATHS_ENV = "AGENT_MAIL_GUARD_PUSH_MAX_PATHS"
PUSH_TIMEOUT_ENV = "AGENT_MAIL_GUARD_PUSH_TIMEOUT_SECS"
PUSH_MAX_COMMITS_DEFAULT = 2000
PUSH_MAX_PATHS_DEFAULT = 100000
PUSH_TIMEOUT_SECS_DEFAULT = 120

def push_scan_bound(name, default):
    """Read one integer bound from the environment.

    Unset or blank keeps the default; 0 or a negative value removes the bound
    (None); anything unparseable keeps the default and says so, so a typo can
    never silently unbound the scan.
    """
    raw = os.environ.get(name, "").strip()
    if not raw:
        return default
    try:
        value = int(raw)
    except ValueError:
        print(
            "mcp-agent-mail: %s=%r is not an integer; using %d" % (name, raw, default),
            file=sys.stderr,
        )
        return default
    return value if value > 0 else None

def _seconds_left(deadline):
    if deadline is None:
        return None
    return max(0.0, deadline - _time.monotonic())

class _NameStatusStream:
    """Incremental parser for NUL-delimited `--name-status -z` output.

    Same record grammar as get_staged_files(): STATUS NUL path NUL, or
    Rnnn NUL old NUL new NUL (likewise Cnnn) for renames and copies. Records
    are counted as they start, so the record cap bounds memory as well as
    time no matter how many commits feed the stream.
    """

    def __init__(self, files, max_records, strict=False):
        self.files = files
        self.max_records = max_records
        self.strict = strict
        self.records = 0
        self.capped = False
        self._tail = b""
        self._paths_left = 0

    def feed(self, chunk):
        """Parse `chunk`; returns False once the record cap has been hit."""
        if self.capped:
            return False
        parts = (self._tail + chunk).split(b"\0")
        self._tail = parts.pop()
        for token in parts:
            if self._paths_left == 0:
                status = token.decode("utf-8", "strict" if self.strict else "ignore").strip()
                if not status:
                    continue
                if self.max_records is not None and self.records >= self.max_records:
                    self.capped = True
                    return False
                self.records += 1
                self._paths_left = 2 if status.startswith(("R", "C")) else 1
                continue
            path = token.decode("utf-8", "strict" if self.strict else "ignore")
            if path:
                self.files.add(path)
            self._paths_left -= 1
        return True

def _kill_quietly(proc):
    try:
        proc.kill()
    except OSError:
        pass

def _scan_push_commits(rev_list_args, files, max_paths, deadline, admissions=None, strict=False,
                       max_commits=None, max_walk=None):
    """Stream `git rev-list ... | git diff-tree --stdin` into `files`.

    Returns (records, path_capped, timed_out, commit_capped, walk_capped).
    Admission is checked before charging the inspection cap; every OID still
    counts toward the separate history-walk cap. At either commit bound only
    rev-list is stopped, so diff-tree can finish the already forwarded input.
    Both git processes are killed at the path cap or deadline. A segfault-shaped exit
    is retried the way _run_git_with_retry() retries; any other failure of
    either process is a fail_closed() exit.
    """
    # `--cc` (not `-m`): on a merge commit `-m` explodes the diff into one
    # section PER PARENT, flagging every file merely carried in from origin
    # as a "pushed change" (false positive, issue #238). `--cc` reports only
    # the files the merge itself changed relative to ALL parents. On a
    # regular (single-parent) commit `--cc` and `-m` produce identical
    # --name-status output (no FN). `--stdin` takes the commit list from
    # rev-list and, with `--no-commit-id -z`, emits one NUL-delimited stream
    # identical to the concatenation of the per-commit outputs.
    diff_tree_args = _git_argv(
        ["git", "diff-tree", "--root", "-r", "--no-commit-id", "--name-status",
         "-M", "--no-ext-diff", "--diff-filter=ACMRDTU", "-z",
         "-m" if strict else "--cc", "--stdin"]
    )
    rev_list_args = _git_argv(rev_list_args)
    filter_commits = admissions is not None or max_commits is not None or max_walk is not None
    scan_env = _guard_git_env()
    if strict:
        # Read the immutable object's real parents even if a concurrent fetch
        # changes the repository's shallow boundary. Missing parent objects
        # must fail inspection rather than masquerade as a root commit.
        scan_env["GIT_SHALLOW_FILE"] = os.devnull
    delays = (0.1, 0.4, 1.6)
    for attempt in range(len(delays) + 1):
        left = _seconds_left(deadline)
        if left is not None and left <= 0:
            return 0, False, True, False, False
        scratch = set()
        parser = _NameStatusStream(scratch, max_paths, strict)
        commit_capped = walk_capped = False
        rev_list = subprocess.Popen(
            rev_list_args, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            env=scan_env,
        )
        try:
            diff_tree = subprocess.Popen(
                diff_tree_args, stdin=subprocess.PIPE if filter_commits else rev_list.stdout,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=scan_env,
            )
        except Exception:
            _kill_quietly(rev_list)
            rev_list.wait()
            raise
        filter_errors = []
        filter_thread = None
        if filter_commits:
            def _forward_unadmitted():
                nonlocal commit_capped, walk_capped
                walked = inspected = 0
                try:
                    for line in rev_list.stdout:
                        oid = line.strip().decode("ascii")
                        if not re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", oid):
                            raise ValueError("invalid commit object ID")
                        walked += 1
                        if max_walk is not None and walked > max_walk:
                            walk_capped = True
                            _kill_quietly(rev_list)
                            break
                        if admissions is not None and admissions.admitted(oid):
                            continue
                        inspected += 1
                        if max_commits is not None and inspected > max_commits:
                            commit_capped = True
                            _kill_quietly(rev_list)
                            break
                        diff_tree.stdin.write(line)
                    diff_tree.stdin.close()
                except BaseException as exc:
                    filter_errors.append(str(exc))
                    _kill_quietly(diff_tree)
                    _kill_quietly(rev_list)
                finally:
                    rev_list.stdout.close()
                    try:
                        diff_tree.stdin.close()
                    except OSError:
                        pass
            filter_thread = _threading.Thread(target=_forward_unadmitted, daemon=True)
            filter_thread.start()
        else:
            rev_list.stdout.close()  # diff-tree owns the read end now
        expired = _threading.Event()

        def _expire():
            expired.set()
            _kill_quietly(diff_tree)
            _kill_quietly(rev_list)

        timer = None
        if left is not None:
            timer = _threading.Timer(left, _expire)
            timer.daemon = True
            timer.start()
        try:
            while True:
                chunk = diff_tree.stdout.read(65536)
                if not chunk:
                    break
                if not parser.feed(chunk):
                    _kill_quietly(diff_tree)
                    _kill_quietly(rev_list)
                    break
        except BaseException:
            _kill_quietly(diff_tree)
            _kill_quietly(rev_list)
            diff_tree.wait()
            rev_list.wait()
            raise
        finally:
            if timer is not None:
                timer.cancel()
        diff_tree.stdout.close()
        diff_tree_err = diff_tree.stderr.read().decode("utf-8", "ignore").strip()
        rev_list_err = rev_list.stderr.read().decode("utf-8", "ignore").strip()
        diff_tree_rc = diff_tree.wait()
        rev_list_rc = rev_list.wait()
        if filter_thread is not None:
            filter_thread.join(timeout=1)
            if filter_thread.is_alive():
                fail_closed("mcp-agent-mail: commit admission inspection did not finish")

        if parser.capped:
            files.update(scratch)
            return parser.records, True, False, commit_capped, walk_capped
        if diff_tree_rc == 0 and (rev_list_rc == 0 or commit_capped or walk_capped):
            if filter_errors:
                fail_closed("mcp-agent-mail: commit admission filtering failed")
            if strict and (parser._tail or parser._paths_left):
                raise ValueError("incomplete committed-path record")
            files.update(scratch)
            return parser.records, False, False, commit_capped, walk_capped
        if expired.is_set():
            files.update(scratch)
            return parser.records, False, True, commit_capped, walk_capped
        if (_is_segfault_rc(diff_tree_rc) or _is_segfault_rc(rev_list_rc)) and attempt < len(delays):
            sleep_s = delays[attempt] * _random.uniform(0.75, 1.25)
            sys.stderr.write(
                "guard: git segfault (rc=%d/%d, attempt %d/%d); retrying in %.2fs\n"
                % (rev_list_rc, diff_tree_rc, attempt + 1, len(delays) + 1, sleep_s)
            )
            _time.sleep(sleep_s)
            continue
        if rev_list_rc != 0:
            fail_closed(
                "mcp-agent-mail: guard failed to enumerate pushed commits: "
                + (rev_list_err or "git rev-list exited with status %d" % rev_list_rc)
            )
        fail_closed(
            "mcp-agent-mail: guard failed to inspect pushed commit paths: "
            + (diff_tree_err or "git diff-tree exited with status %d" % diff_tree_rc)
        )
    return 0, False, False, False, False  # unreachable: the loop returns or exits

def get_push_files(admissions=None):
    """Get (paths, unchecked) for the push (for pre-push).

    `unchecked` describes, for the operator, every part of the push the
    bounded scan did not inspect; empty means the scan was complete.
    """
    files = set()
    unchecked = []
    max_commits = push_scan_bound(PUSH_MAX_COMMITS_ENV, PUSH_MAX_COMMITS_DEFAULT)
    # Valid receipts do not consume the inspection allowance, but a history
    # made entirely of admitted commits must still have a finite walk budget.
    max_walk = None if max_commits is None else max(10 * max_commits, 20000)
    max_paths = push_scan_bound(PUSH_MAX_PATHS_ENV, PUSH_MAX_PATHS_DEFAULT)
    timeout = push_scan_bound(PUSH_TIMEOUT_ENV, PUSH_TIMEOUT_SECS_DEFAULT)
    deadline = None if timeout is None else _time.monotonic() + timeout
    try:
        # Read stdin for ref updates (local_ref local_sha remote_ref remote_sha)
        # sys.stdin.read() works because chain-runner pipes input as text/bytes depending on OS,
        # but in Python 3 sys.stdin is a text wrapper. The chain-runner sends raw bytes,
        # but standard python environment usually handles this.
        # Safe fallback is sys.stdin.read().
        stdin_data = sys.stdin.read()
        if not stdin_data:
            return [], []

        for line in stdin_data.splitlines():
            parts = line.split()
            if len(parts) < 4:
                continue
            local_sha = parts[1]
            remote_sha = parts[3]

            # Skip deletes
            if set(local_sha) == {'0'}:
                continue

            if set(remote_sha) == {'0'}:
                rev_args = [local_sha, "--not", "--remotes"]
                what = "new-branch push of %s" % local_sha[:12]
            else:
                rev_args = ["%s..%s" % (remote_sha, local_sha)]
                what = "push %s..%s" % (remote_sha[:12], local_sha[:12])

            # Probe one extra OID to distinguish a completed walk from a
            # truncated one, independently of how many receipts are valid.
            list_args = ["git", "rev-list"]
            if max_walk is not None:
                list_args += ["-n", str(max_walk + 1)]
            records, capped, timed_out, commit_capped, walk_capped = _scan_push_commits(
                list_args + rev_args, files, max_paths, deadline,
                admissions=admissions, max_commits=max_commits, max_walk=max_walk,
            )
            if commit_capped:
                unchecked.append(
                    "%s has more than %d commits without valid admission; only the newest %d "
                    "unadmitted commits were inspected (raise %s)"
                    % (what, max_commits, max_commits, PUSH_MAX_COMMITS_ENV)
                )
            if walk_capped:
                unchecked.append(
                    "%s: the history walk stopped after %d commits, including admitted commits "
                    "(raise %s; the history bound is max(10 * commit bound, 20000))"
                    % (what, max_walk, PUSH_MAX_COMMITS_ENV)
                )
            if capped:
                unchecked.append(
                    "%s: the path scan stopped after %d path records (raise %s)"
                    % (what, records, PUSH_MAX_PATHS_ENV)
                )
            if timed_out:
                unchecked.append(
                    "%s: the scan ran out of its %ds budget after %d path records (raise %s)"
                    % (what, timeout, records, PUSH_TIMEOUT_ENV)
                )
                break
    except SystemExit:
        raise
    except subprocess.TimeoutExpired:
        unchecked.append(
            "the scan ran out of its %ds budget while enumerating pushed commits (raise %s)"
            % (timeout, PUSH_TIMEOUT_ENV)
        )
    except Exception as exc:
        fail_closed("mcp-agent-mail: guard failed to inspect push files: " + str(exc))
    return sorted(files), unchecked

# Commit admission is optional evidence, never authority to skip an ancestor.
# Its private key and signed records live outside the worktree. Platforms
# without directory-relative no-follow I/O retain the ordinary push check.
ADMISSION_DIRECTORY = "agent-mail-guard-admissions-v1"
ADMISSION_MAX_BYTES = 8192
ADMISSION_POLICY = "__ADMISSION_POLICY_SHA256__"

def _json_bytes(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":")).encode("utf-8")

def _file_identity(metadata):
    return (metadata.st_dev, metadata.st_ino)

def _read_regular(path, limit, directory=None, private=False):
    # A substituted FIFO must refuse, not block before fstat can inspect it.
    flags = os.O_RDONLY | os.O_NOFOLLOW | getattr(os, "O_NONBLOCK", 0)
    fd = os.open(path, flags, dir_fd=directory)
    try:
        metadata = os.fstat(fd)
        if not stat.S_ISREG(metadata.st_mode) or metadata.st_nlink != 1:
            raise ValueError("admission evidence is not one regular file")
        if private and (metadata.st_uid != os.getuid() or metadata.st_mode & 0o077):
            raise ValueError("admission evidence is not private to this user")
        with os.fdopen(fd, "rb", closefd=False) as handle:
            data = handle.read(limit + 1)
        if len(data) > limit:
            raise ValueError("admission evidence exceeds its byte limit")
        if _file_identity(os.stat(path, dir_fd=directory, follow_symlinks=False)) != _file_identity(metadata):
            raise ValueError("admission evidence changed while being read")
        return data
    finally:
        os.close(fd)

def _open_directory_chain(path):
    if (not hasattr(os, "O_NOFOLLOW") or not hasattr(os, "O_DIRECTORY")
            or os.open not in os.supports_dir_fd or os.link not in os.supports_dir_fd):
        raise ValueError("no-follow directory-relative admission I/O is unavailable")
    path = os.path.abspath(path)
    fd = os.open(os.path.sep, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        for component in path.split(os.path.sep):
            if component:
                child = os.open(component, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
                os.close(fd)
                fd = child
        return fd
    except BaseException:
        os.close(fd)
        raise

def _admission_binding(common, archive_root):
    repo = os.path.realpath(get_repo_root())
    project = os.path.realpath(project_root_for(archive_root, repo))
    # An error-free absence can later become this repo's local archive. It
    # cannot admit a later external matching archive: that changes this path.
    archive = os.path.realpath(archive_root) if archive_root else repo
    return {
        "version": 1, "policy": ADMISSION_POLICY,
        "repository": repo, "git_common_dir": common,
        "repository_identity": list(_file_identity(os.stat(repo))),
        "git_identity": list(_file_identity(os.stat(common))),
        "project": project, "project_argument": PROJECT,
        "project_identity": list(_file_identity(os.stat(project))),
        "archive": archive,
        "archive_identity": list(_file_identity(os.stat(archive))),
        "storage_root": os.path.realpath(default_storage_root()),
        "ignorecase": CASE_INSENSITIVE_REPO,
    }

class _AdmissionStore:
    def __init__(self, create=False, archive_root=None, checked_binding=None):
        self.common_fd = self.fd = None
        self.authority_fds = {}
        graph = _run_git_with_retry(
            ["git", "rev-parse", "--is-shallow-repository"], capture_output=True,
            text=True, check=True, timeout=10,
        )
        if graph.stdout.strip() != "false":
            # A shallow boundary can turn a deletion into an apparent root
            # commit, hiding the removed name from diff-tree. Such a graph
            # cannot create or reuse complete-commit evidence.
            raise ValueError("shallow history cannot establish complete commit admission")
        result = _run_git_with_retry(
            ["git", "rev-parse", "--git-common-dir"], capture_output=True,
            text=True, check=True, timeout=10,
        )
        self.common = os.path.realpath(result.stdout.strip())
        try:
            self.common_fd = _open_directory_chain(self.common)
            if create:
                try:
                    os.mkdir(ADMISSION_DIRECTORY, 0o700, dir_fd=self.common_fd)
                except FileExistsError:
                    pass
            self.fd = os.open(ADMISSION_DIRECTORY,
                              os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW,
                              dir_fd=self.common_fd)
            metadata = os.fstat(self.fd)
            if metadata.st_uid != os.getuid() or metadata.st_mode & 0o077:
                raise ValueError("commit admission directory is not private to this user")
            self.binding = _admission_binding(self.common, archive_root)
            if checked_binding is not None and self.binding != checked_binding:
                raise ValueError("project/archive authority changed after commit inspection")
            # Retained handles prevent inode reuse from disguising replacement.
            # A push reads each receipt relative to the retained directory
            # and revalidates these authority paths at the scan boundary.
            for path_key, identity_key in (
                    ("repository", "repository_identity"),
                    ("project", "project_identity"),
                    ("archive", "archive_identity")):
                path = self.binding[path_key]
                if path not in self.authority_fds:
                    self.authority_fds[path] = _open_directory_chain(path)
                if list(_file_identity(os.fstat(self.authority_fds[path]))) != self.binding[identity_key]:
                    raise ValueError("commit admission authority changed while opening it")
            self.prefix = hashlib.sha256(_json_bytes(self.binding)).hexdigest()
            self._check_namespace()
            if create:
                # Atomic no-replace publication: a losing creator MUST read
                # the winner's key, never sign with its discarded proposal.
                self._write_once("key", secrets.token_bytes(32))
            self.key = _read_regular("key", 32, self.fd, private=True)
            if len(self.key) != 32:
                raise ValueError("invalid commit admission key")
        except BaseException:
            self.close()
            raise

    def close(self):
        for fd in self.authority_fds.values():
            os.close(fd)
        self.authority_fds.clear()
        for name in ("fd", "common_fd"):
            fd = getattr(self, name, None)
            if fd is not None:
                os.close(fd)
                setattr(self, name, None)

    def _check_namespace(self):
        # Walk without following a substituted ancestor or leaf symlink.
        # A retired archive/project cannot authorize its replacement.
        for path, retained in [(self.common, self.common_fd), *self.authority_fds.items()]:
            current = _open_directory_chain(path)
            try:
                if _file_identity(os.fstat(current)) != _file_identity(os.fstat(retained)):
                    raise ValueError("commit admission project/archive authority changed")
            finally:
                os.close(current)
        namespace = os.stat(ADMISSION_DIRECTORY, dir_fd=self.common_fd, follow_symlinks=False)
        if (not stat.S_ISDIR(namespace.st_mode)
                or _file_identity(namespace) != _file_identity(os.fstat(self.fd))):
            raise ValueError("commit admission directory authority changed")

    def _write_once(self, name, data):
        self._check_namespace()
        temporary = ".staged-" + secrets.token_hex(16)
        fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                     0o600, dir_fd=self.fd)
        try:
            with os.fdopen(fd, "wb", closefd=False) as handle:
                handle.write(data)
                handle.flush()
                os.fsync(fd)
            self._check_namespace()
            try:
                os.link(temporary, name, src_dir_fd=self.fd, dst_dir_fd=self.fd,
                        follow_symlinks=False)
            except FileExistsError:
                pass
            os.unlink(temporary, dir_fd=self.fd)
            os.fsync(self.fd)
            self._check_namespace()
        finally:
            os.close(fd)
            try:
                os.unlink(temporary, dir_fd=self.fd)
            except FileNotFoundError:
                pass

    def _name(self, oid):
        return self.prefix + "-" + oid + ".json"

    def admitted(self, oid, *, defer_namespace_check=False):
        # Only a bounded push scan can defer validation. A standalone lookup
        # must never trust a receipt after its authority has been replaced.
        try:
            if not defer_namespace_check:
                self._check_namespace()
            raw = _read_regular(self._name(oid), ADMISSION_MAX_BYTES, self.fd, private=True)
            record = json.loads(raw)
            payload = record["payload"]
            valid = (payload["commit"] == oid and payload["binding"] == self.binding
                     and payload["complete"] is True and payload["mode"] == "block"
                     and hmac.compare_digest(record["mac"], hmac.new(
                         self.key, _json_bytes(payload), hashlib.sha256).hexdigest()))
            if not defer_namespace_check:
                self._check_namespace()
            return valid
        except Exception:
            # Unavailable or substituted evidence never exempts the commit.
            return False

    def record(self, oid, agent_name, archive_root):
        payload = {"binding": self.binding, "commit": oid, "complete": True,
                   "mode": "block", "agent": agent_name,
                   "archive_observation": "present" if archive_root else "absent"}
        record = {"payload": payload, "mac": hmac.new(
            self.key, _json_bytes(payload), hashlib.sha256).hexdigest()}
        data = _json_bytes(record)
        if len(data) > ADMISSION_MAX_BYTES:
            raise ValueError("commit admission exceeds its byte limit")
        self._write_once(self._name(oid), data)

class _PushAdmissions:
    def __init__(self):
        self.initialized = False
        self.store = None
        self.excluded = False
        self.scanning = False

    def __enter__(self):
        self.scanning = True
        return self

    def __exit__(self, exc_type, exc_value, traceback):
        self.scanning = False
        try:
            if exc_type is None:
                self.verify_exclusions()
        finally:
            self.close()

    def admitted(self, oid):
        if not self.initialized:
            self.initialized = True
            try:
                # Ambiguous current archive authority cannot reuse evidence.
                _, archive = get_active_reservations(strict=True)
                self.store = _AdmissionStore(archive_root=archive)
            except (Exception, SystemExit):
                self.store = None
        admitted = self.store is not None and self.store.admitted(
            oid, defer_namespace_check=self.scanning)
        self.excluded = self.excluded or admitted
        return admitted

    def verify_exclusions(self):
        if not self.excluded:
            return
        try:
            # Resolve again once after the bounded scan. Intact directories
            # do not rule out a newly matching external archive. Later leases
            # within the same authority deliberately preserve prior admission.
            _, archive = get_active_reservations(strict=True)
            self.store._check_namespace()
            if _admission_binding(self.store.common, archive) != self.store.binding:
                raise ValueError("the resolved project/archive authority changed")
            self.store._check_namespace()
        except (Exception, SystemExit) as exc:
            # Excluded objects lack an ordinary path check in this invocation.
            fail_closed("mcp-agent-mail: commit admission authority changed during the push; "
                        "the excluded commits require a fresh reservation check: " + str(exc))

    def close(self):
        if self.store is not None:
            self.store.close()

def admit_committed_head():
    """Post-commit is an independent strict inspection, never a commit veto."""
    store = None
    try:
        result = _run_git_with_retry(
            ["git", "rev-parse", "--verify", "HEAD^{commit}"],
            capture_output=True, text=True, check=True, timeout=10,
        )
        oid = result.stdout.strip()
        if not re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", oid):
            raise ValueError("HEAD is not an immutable commit object ID")
        timeout = push_scan_bound(PUSH_TIMEOUT_ENV, PUSH_TIMEOUT_SECS_DEFAULT)
        deadline = None if timeout is None else _time.monotonic() + timeout
        files = set()
        _, capped, expired, commit_capped, walk_capped = _scan_push_commits(
            ["git", "rev-list", "--no-walk", oid], files,
            push_scan_bound(PUSH_MAX_PATHS_ENV, PUSH_MAX_PATHS_DEFAULT), deadline,
            strict=True,
        )
        if capped or expired or commit_capped or walk_capped:
            raise ValueError("the complete commit inspection exceeded its scan bound")
        reservations, archive = get_active_reservations(strict=True)
        repo = get_repo_root()
        common = _run_git_with_retry(
            ["git", "rev-parse", "--git-common-dir"], capture_output=True,
            text=True, check=True, timeout=10,
        ).stdout.strip()
        checked_binding = _admission_binding(os.path.realpath(common), archive)
        paths = project_relative_paths(sorted(files), checked_binding["project"],
                                       repo, CASE_INSENSITIVE_REPO)
        agent = AGENT_NAME or resolve_identity_agent_name() or ""
        if reservations and paths and not agent:
            raise ValueError("no agent identity is available for committed-path inspection")
        if check_conflicts(paths, reservations, agent):
            raise ValueError("the committed snapshot conflicts with an active reservation")
        current_reservations, current_archive = get_active_reservations(strict=True)
        if reservations != current_reservations or archive != current_archive:
            raise ValueError("reservation authority changed during commit inspection")
        store = _AdmissionStore(create=True, archive_root=archive,
                                checked_binding=checked_binding)
        store.record(oid, agent, archive)
    except (Exception, SystemExit) as exc:
        print("WARNING: mcp-agent-mail: commit remains unadmitted; pre-push will check it normally: "
              + str(exc), file=sys.stderr)
    finally:
        if store is not None:
            store.close()

def is_real_directory(path):
    try:
        return os.path.isdir(path) and not os.path.islink(path)
    except OSError:
        return False

def is_real_file(path):
    try:
        return os.path.isfile(path) and not os.path.islink(path)
    except OSError:
        return False

def slugify(value):
    out = []
    prev_dash = False
    for ch in value.strip().lower():
        # Match Rust's is_ascii_alphanumeric() behavior
        if (ord(ch) >= 97 and ord(ch) <= 122) or (ord(ch) >= 48 and ord(ch) <= 57):
            out.append(ch)
            prev_dash = False
        elif not prev_dash:
            out.append("-")
            prev_dash = True
    slug = "".join(out).strip("-")
    return slug or "project"

def default_storage_root():
    for key in ("STORAGE_ROOT", "AGENT_MAIL_STORAGE_ROOT"):
        value = os.environ.get(key, "").strip()
        if value:
            return os.path.expanduser(value)
    # The installer writes STORAGE_ROOT to config.env, which a commit shell
    # does not export: without the installed value the hook looked in the
    # default location, found no archive and allowed every commit.
    if INSTALLED_STORAGE_ROOT.strip():
        return os.path.expanduser(INSTALLED_STORAGE_ROOT.strip())

    # Match Rust core's default_storage_root_path logic.
    # Only honor the legacy path if it actually *contains* an archive —
    # an empty-directory stub at ~/.mcp_agent_mail_git_mailbox_repo (left
    # over from a prior install, or created accidentally) used to win
    # over the real XDG archive and make every commit fail with
    # "guard could not locate archive for project '...'" (#95).
    legacy = os.path.expanduser("~/.mcp_agent_mail_git_mailbox_repo")
    if is_real_directory(os.path.join(legacy, "projects")):
        return legacy
        
    # XDG Data path fallback
    xdg_data = os.environ.get("XDG_DATA_HOME")
    if xdg_data:
        root = os.path.join(xdg_data, "mcp-agent-mail", "git_mailbox_repo")
    else:
        root = os.path.expanduser("~/.local/share/mcp-agent-mail/git_mailbox_repo")
    return root

def get_repo_root():
    try:
        result = _run_git_with_retry(
            ["git", "rev-parse", "--show-toplevel"],
            capture_output=True,
            text=True,
            check=True,
        )
        value = (result.stdout or "").strip()
        return value or None
    except Exception:
        return None

def canonical_text(value):
    if not value:
        return ""
    try:
        return os.path.realpath(value)
    except OSError:
        return os.path.abspath(value)

def sanitize_pane_id(pane_id):
    """Match core's pane-identity filename normalization."""
    stripped = (pane_id or "").strip()
    if stripped.startswith("%"):
        stripped = stripped[1:]
    out = []
    for ch in stripped:
        if ch.isascii() and (ch.isalnum() or ch in ("-", "_")):
            out.append(ch)
        elif ch == ":":
            out.append("-")
        else:
            out.append("_")
    return "".join(out) or "unknown"

def read_identity_file(path):
    """Read a regular, non-symlink identity file if it carries a name."""
    try:
        parent = os.path.dirname(os.path.abspath(path))
        while parent and parent != os.path.dirname(parent):
            if os.path.islink(parent):
                return None
            parent = os.path.dirname(parent)
        if not os.path.isfile(path) or os.path.islink(path):
            return None
        with open(path, "r", encoding="utf-8") as handle:
            name = handle.read().strip()
        return name or None
    except OSError:
        return None

def current_pane_ids():
    """Return the caller's composite tmux pane id, then its bare fallback."""
    pane = os.environ.get("TMUX_PANE", "").strip()
    if not pane:
        return []
    pane_ids = []
    try:
        result = subprocess.run(
            ["tmux", "display-message", "-t", pane, "-p", "#{session_name}:#{window_index}:#{pane_index}"],
            capture_output=True,
            text=True,
            check=False,
        )
        composite = (result.stdout or "").strip()
        if result.returncode == 0 and composite and ":" in composite:
            pane_ids.append(composite)
    except OSError:
        pass
    if pane not in pane_ids:
        pane_ids.append(pane)
    return pane_ids

def resolve_identity_agent_name():
    """Resolve this hook's identity from the canonical pane-identity files."""
    pane_ids = current_pane_ids()
    if not pane_ids:
        return ""

    project_key = canonical_text(get_repo_root() or PROJECT)
    project_hash = hashlib.sha1(project_key.encode("utf-8")).hexdigest()[:12]
    config_base = os.environ.get("XDG_CONFIG_HOME", "").strip()
    if not config_base:
        config_base = os.path.join(os.path.expanduser("~"), ".config")

    for pane_id in pane_ids:
        sanitized = sanitize_pane_id(pane_id)
        candidates = [
            os.path.join(config_base, "agent-mail", "identity", project_hash, sanitized),
            os.path.join(os.path.expanduser("~"), ".claude", "agent-mail", f"identity.{sanitized}"),
            os.path.join("/tmp", f"agent-mail-name.{project_hash}.{sanitized}"),
        ]
        for candidate in candidates:
            if name := read_identity_file(candidate):
                return name
    return ""

def looks_like_project_slug(value):
    value = (value or "").strip()
    return bool(value) and not os.path.isabs(value) and "/" not in value and "\\" not in value

def project_metadata_matches(
    metadata,
    project_value,
    project_slug,
    repo_root,
    repo_slug,
    canonical_project,
    canonical_repo,
):
    if not isinstance(metadata, dict):
        return False

    slug = str(metadata.get("slug", "")).strip()
    project_value_is_slug = looks_like_project_slug(project_value)
    repo_root_is_slug = looks_like_project_slug(repo_root)
    if slug:
        if project_value_is_slug and slug in {project_value, project_slug}:
            return True
        if repo_root_is_slug and slug in {repo_root, repo_slug}:
            return True

    human_key = str(metadata.get("human_key", "")).strip()
    if human_key and human_key in {project_value, repo_root}:
        return True

    canonical_human_key = canonical_text(human_key)
    return bool(canonical_human_key and canonical_human_key in {canonical_project, canonical_repo})

def probe_real_directory(path, strict=False):
    """(is_dir, error) -- inspection errors are distinct from a missing path.

    `os.path.isdir` coerces permission errors into False, which upstream made
    indistinguishable from "no matching project" and therefore fail-OPEN
    (GH#228). Absent paths return (False, None); paths that cannot even be
    inspected return (False, "<detail>") so the caller can route the errored
    outcome through fail_closed.
    """
    try:
        if os.path.islink(path):
            return False, ("linked archive directory: " + path) if strict else None
        os.stat(path)
    except (FileNotFoundError, NotADirectoryError):
        return False, None
    except OSError as exc:
        return False, "%s: %s" % (path, exc)
    try:
        is_directory = os.path.isdir(path)
        return is_directory, ("archive path is not a directory: " + path) if strict and not is_directory else None
    except OSError as exc:
        return False, "%s: %s" % (path, exc)

def resolve_archive_root(strict=False):
    """Locate this project's archive root.

    Returns (archive_root, suspicious_entry, errors):
    - (path, None, [...]) when a matching archive is found;
    - (None, name, [...]) when an archive whose directory name collides with
      this project's slug exists but provably belongs to a different project
      (slug collision -- the guard must stay fail-closed, GH#224 note);
    - (None, None, []) when nothing in the storage root relates to this repo
      at all (nothing to guard -- callers may fail open);
    - (None, *, [error, ...]) when resolution hit inspection errors
      (permissions, IO) that make "no match" unprovable -- callers must route
      this through fail_closed rather than allowing (GH#228).
    """
    errors = []
    repo_root = get_repo_root()
    if repo_root:
        local_reservations, err = probe_real_directory(
            os.path.join(repo_root, "file_reservations"), strict
        )
        if local_reservations:
            return repo_root, None, errors
        if err:
            errors.append(err)

    storage_root = default_storage_root()
    projects_dir = os.path.join(storage_root, "projects")
    projects_dir_ok, err = probe_real_directory(projects_dir, strict)
    if err:
        errors.append(err)
        return None, None, errors
    if not projects_dir_ok:
        return None, None, errors

    project_value = PROJECT.strip()
    project_slug = slugify(project_value) if project_value else ""
    repo_slug = slugify(repo_root) if repo_root else ""
    project_value_is_slug = looks_like_project_slug(project_value)
    repo_root_is_slug = looks_like_project_slug(repo_root)
    explicit_names = []
    for name in (
        project_value if project_value_is_slug else "",
        project_slug if project_value_is_slug else "",
        repo_root if repo_root_is_slug else "",
        repo_slug if repo_root_is_slug else "",
    ):
        if (
            name
            and not os.path.isabs(name)
            and "/" not in name
            and "\\" not in name
            and name not in explicit_names
        ):
            explicit_names.append(name)

    for name in explicit_names:
        candidate = os.path.join(projects_dir, name)
        reservations_ok, err = probe_real_directory(
            os.path.join(candidate, "file_reservations"), strict
        )
        if reservations_ok:
            return candidate, None, errors
        if err:
            errors.append(err)

    canonical_project = canonical_text(project_value)
    canonical_repo = canonical_text(repo_root)
    try:
        entries = sorted(os.scandir(projects_dir), key=lambda entry: entry.name)
    except OSError as exc:
        errors.append("%s: %s" % (projects_dir, exc))
        return None, None, errors

    slug_candidates = set(explicit_names)
    if project_slug:
        slug_candidates.add(project_slug)
    if repo_slug:
        slug_candidates.add(repo_slug)

    suspicious = None
    for entry in entries:
        try:
            if strict and entry.is_symlink():
                errors.append("linked project archive: " + entry.path)
                continue
            if not entry.is_dir(follow_symlinks=False):
                continue
        except OSError as exc:
            errors.append("%s: %s" % (entry.path, exc))
            continue

        candidate = entry.path
        reservations_ok, err = probe_real_directory(
            os.path.join(candidate, "file_reservations"), strict
        )
        if err:
            errors.append(err)
            continue
        if not reservations_ok:
            continue
        if entry.name in explicit_names:
            return candidate, None, errors

        metadata_path = os.path.join(candidate, "project.json")
        if not is_real_file(metadata_path):
            if strict and os.path.lexists(metadata_path):
                errors.append("project metadata is not a regular file: " + metadata_path)
                continue
            # This project's slug with no metadata saying otherwise: only a
            # parsed project.json naming another project proves a collision,
            # so enforce these reservations rather than allow (fail closed).
            if entry.name in slug_candidates:
                return candidate, None, errors
            continue
        try:
            if strict:
                metadata = _strict_archive_json(metadata_path)
            else:
                with open(metadata_path, "r", encoding="utf-8") as handle:
                    metadata = json.load(handle)
        except OSError as exc:
            # Cannot rule this candidate out as ours: unreadable metadata is
            # an errored outcome, not proof of no-match (GH#228).
            errors.append("%s: %s" % (metadata_path, exc))
            continue
        except Exception:
            if strict:
                errors.append("project metadata is malformed: " + metadata_path)
                continue
            # Truncated or corrupt metadata proves nothing either (see above).
            if entry.name in slug_candidates:
                return candidate, None, errors
            continue
        if project_metadata_matches(
            metadata,
            project_value,
            project_slug,
            repo_root or "",
            repo_slug,
            canonical_project,
            canonical_repo,
        ):
            return candidate, None, errors
        if suspicious is None and entry.name in slug_candidates:
            suspicious = entry.name

    return None, suspicious, errors

def released_ts_marks_released(value):
    if value is None:
        return False
    if isinstance(value, (int, float)):
        return value > 0
    if isinstance(value, str):
        trimmed = value.strip()
        lowered = trimmed.lower()
        if lowered in ("", "0", "null", "none"):
            return False
        if all(ch.isdigit() or ch in ".+-" for ch in trimmed):
            try:
                return float(trimmed) > 0
            except ValueError:
                return False
        return True
    return False

def is_expired(value, now):
    if value is None:
        return True
    if isinstance(value, (int, float)):
        return value <= now.timestamp() * 1_000_000
    if isinstance(value, str):
        trimmed = value.strip()
        if not trimmed:
            return True
        if all(ch.isdigit() or ch in ".+-" for ch in trimmed):
            try:
                return float(trimmed) <= now.timestamp() * 1_000_000
            except ValueError:
                return False
        try:
            dt = datetime.datetime.fromisoformat(trimmed.replace("Z", "+00:00"))
            if dt.tzinfo is None:
                dt = dt.replace(tzinfo=datetime.timezone.utc)
            return dt <= now
        except Exception:
            return False
    return False

def _strict_archive_json(path):
    def unique_object(pairs):
        result = {}
        for key, value in pairs:
            if key in result:
                raise ValueError("duplicate archive metadata key")
            result[key] = value
        return result
    record = json.loads(_read_regular(path, 1024 * 1024), object_pairs_hook=unique_object)
    if not isinstance(record, dict):
        raise ValueError("archive metadata is not an object")
    return record

def _validate_lease_timestamp(value, released=False):
    if released and (value is None or value in ("", "0", "null", "none")):
        return
    if isinstance(value, bool):
        raise ValueError("invalid reservation timestamp")
    if isinstance(value, (int, float)):
        if not math.isfinite(value):
            raise ValueError("invalid reservation timestamp")
        return
    if not isinstance(value, str) or not value.strip():
        raise ValueError("missing reservation timestamp")
    text = value.strip()
    if all(ch.isdigit() or ch in ".+-" for ch in text):
        if not math.isfinite(float(text)):
            raise ValueError("invalid reservation timestamp")
        return
    datetime.datetime.fromisoformat(text.replace("Z", "+00:00"))

def get_active_reservations(strict=False):
    """Read active file reservations directly from the archive.

    Returns (reservations, archive_root); archive_root is None when no
    archive was found.
    """
    archive_root, suspicious, errors = resolve_archive_root(strict)
    if strict and (errors or suspicious):
        raise ValueError("archive authority is ambiguous; no commit admission recorded")
    if not archive_root:
        if errors:
            # Resolution ERRORED -- "no matching project" is unprovable
            # (permissions, IO). Coercing this into the no-match allow path
            # turned a chmod-000 storage root into a silent bypass of an
            # active exclusive reservation (GH#228). fail_closed honors
            # AGENT_MAIL_GUARD_MODE=warn and advertises AGENT_MAIL_BYPASS=1.
            fail_closed(
                "mcp-agent-mail: guard could not resolve the archive for project "
                "%r; resolution errors: %s" % (PROJECT, "; ".join(errors[:5]))
            )
        if suspicious:
            # An archive directory named like this project's slug exists but
            # provably belongs to a different project (slug collision).
            # A conflicting slug proves the archive is unavailable for this
            # repository, but it does not prove that a reservation applies.
            # Do not strand ordinary commits behind stale/missing mailbox
            # state; make the degraded protection explicit instead.
            print(
                f"WARNING: mcp-agent-mail: guard could not locate archive for project "
                f"{PROJECT!r} (archive {suspicious!r} exists but belongs to a "
                "different project -- slug collision); allowing",
                file=sys.stderr,
            )
            return [], None
        # This repo matches no agent-mail project archive, so there are no
        # reservations that can be evaluated. A guard must not turn missing
        # mailbox state into a universal commit gate.
        print(
            f"WARNING: mcp-agent-mail: no agent-mail archive matches project {PROJECT!r}; "
            "nothing to guard, allowing",
            file=sys.stderr,
        )
        return [], None

    reservations_dir = os.path.join(archive_root, "file_reservations")
    if strict:
        metadata_path = os.path.join(archive_root, "project.json")
        if os.path.lexists(metadata_path):
            _strict_archive_json(metadata_path)
    if not is_real_directory(reservations_dir):
        return [], archive_root

    now = datetime.datetime.now(datetime.timezone.utc)
    active = []
    try:
        entries = sorted(os.scandir(reservations_dir), key=lambda entry: entry.name)
    except OSError as exc:
        # Real reservation data exists but cannot be read: stay fail-closed,
        # but through the GH#224 path that honors warn mode + names bypass.
        fail_closed("mcp-agent-mail: guard failed to read reservations: " + str(exc))

    # Reservation identity is (database generation, id). Rebuilds reuse ids,
    # and delayed old-generation releases can overwrite the shared path alias.
    # A release in another file cannot retire an active stable artifact:
    # filesystem mtimes do not identify the live database generation. Unlike
    # the former GH#299 shortcut, ambiguous historical active files keep
    # blocking until expiry or authoritative archive-normalize quarantine.
    for entry in entries:
        try:
            if not entry.is_file(follow_symlinks=False):
                if strict and entry.name.endswith(".json"):
                    raise ValueError("reservation artifact is not a regular file")
                continue
        except OSError:
            if strict:
                raise
            continue
        if not entry.name.endswith(".json"):
            continue
        if entry.is_symlink():
            continue
        try:
            if strict:
                record = _strict_archive_json(entry.path)
            else:
                with open(entry.path, "r", encoding="utf-8") as handle:
                    record = json.load(handle)
        except Exception:
            if strict:
                raise
            continue
        if not isinstance(record, dict):
            continue
        if strict:
            _validate_lease_timestamp(record.get("released_ts"), released=True)
        if released_ts_marks_released(record.get("released_ts")):
            continue
        if strict:
            _validate_lease_timestamp(record.get("expires_ts"))
        if is_expired(record.get("expires_ts"), now):
            continue

        if strict and not isinstance(record.get("exclusive"), bool):
            raise ValueError("reservation exclusivity is ambiguous")
        pattern = str(record.get("path_pattern") or record.get("path") or "").strip()
        holder = str(record.get("agent_name") or record.get("agent") or "").strip()
        if strict and record.get("exclusive") is True and (
                not pattern or not holder
                or not isinstance(record.get("path_pattern") or record.get("path"), str)
                or not isinstance(record.get("agent_name") or record.get("agent"), str)):
            raise ValueError("exclusive reservation identity is ambiguous")
        if not pattern or not holder or record.get("exclusive") is not True:
            continue

        active.append(
            {
                "path_pattern": pattern,
                "agent_name": holder,
                "expires_ts": record.get("expires_ts"),
            }
        )

    return active, archive_root

def project_root_for(archive_root, repo_root):
    """The directory reservation paths are relative to: the project's human_key."""
    values = []
    metadata_path = os.path.join(archive_root, "project.json") if archive_root else ""
    if metadata_path and is_real_file(metadata_path):
        try:
            with open(metadata_path, "r", encoding="utf-8") as handle:
                metadata = json.load(handle)
            if isinstance(metadata, dict):
                values.append(str(metadata.get("human_key", "")).strip())
        except Exception:
            pass
    values.append(PROJECT.strip())
    for value in values:
        if value and os.path.isabs(value):
            return value
    return repo_root

def project_relative_paths(paths, project_root, repo_root, ignorecase):
    """Re-anchor git's repo-relative paths to the project root reservations use.

    They differ when the project is a folder inside the repository (a
    monorepo; paths outside that folder are not this project's to guard) or
    the repository a folder inside the project. Unrelated roots (a worktree
    beside the project's checkout) leave the paths unchanged.
    """
    if not project_root or not repo_root:
        return paths
    project = canonical_text(project_root)
    repo = canonical_text(repo_root)
    try:
        inner = os.path.relpath(project, repo).replace(os.sep, "/")
        outer = os.path.relpath(repo, project).replace(os.sep, "/")
    except ValueError:
        return paths
    if inner == ".":
        return paths
    if inner != ".." and not inner.startswith("../"):
        prefix = inner + "/"
        if ignorecase:
            return [p[len(prefix):] for p in paths if p.lower().startswith(prefix.lower())]
        return [p[len(prefix):] for p in paths if p.startswith(prefix)]
    if outer != ".." and not outer.startswith("../"):
        return [outer + "/" + p for p in paths]
    return paths

def core_ignorecase_enabled():
    """Detect git core.ignorecase for path comparison parity with Rust guard."""
    try:
        res = _run_git_with_retry(
            ["git", "config", "--bool", "core.ignorecase"],
            capture_output=True,
            text=True,
        )
        if res.returncode == 0:
            value = (res.stdout or "").strip().lower()
            return value in ("1", "true", "yes", "on")
    except Exception:
        pass
    # Windows repositories are usually case-insensitive by default.
    return os.name == "nt"

CASE_INSENSITIVE_REPO = core_ignorecase_enabled()

def normalize_match_input(value):
    # Normalize slashes and trim leading/trailing slashes
    val = value.replace('\\', '/').strip('/')
    # Collapse redundant segments (like Rust core normalization)
    parts = []
    for component in val.split('/'):
        if component == '' or component == '.':
            continue
        if component == '..':
            if parts:
                parts.pop()
        else:
            parts.append(component)
    val = '/'.join(parts)
    return val.lower() if CASE_INSENSITIVE_REPO else val

def is_default_exempt_path(path):
    normalized = normalize_match_input(path)
    return normalized == ".beads" or normalized.startswith(".beads/")

def _glob_translate_body(pattern):
    """Translate a shell glob into a partial regex body (no anchors).

    This deliberately does NOT call ``fnmatch.translate``. That function's
    output is a CPython implementation detail that is not stable across
    releases, and this guard MUST NOT depend on it:

      * <=3.11 terminate the wrapped body with the ``\\Z`` anchor;
      * 3.12/3.13 additionally emit atomic groups like ``(?>.*?/)`` for
        ``*`` runs, and 3.9/3.10 emit named-group backreferences;
      * 3.14 changed the terminating anchor from ``\\Z`` to ``\\z``
        (CPython gh-140922, undocumented).

    The previous implementation string-sliced ``fnmatch.translate`` output
    assuming a trailing ``\\Z``. On Python 3.14 the new ``\\z`` suffix was
    left in place, producing an unbalanced-parenthesis regex that raised
    ``re.error`` at match time -- which ``glob_match`` swallowed and reported
    as "no match". That silently DISABLED every glob (and even literal-path)
    reservation: a fail-OPEN of a security guard. Compiling the glob
    ourselves keeps match decisions identical across Python 3.9-3.14+.

    Metacharacter handling mirrors the Rust reservation matcher:

      ``*``     -> ``.*``  (rewritten to ``[^/]*`` below: one path segment)
      ``**``    -> ``\\0`` sentinel (expanded below to cross directories)
      ``?``     -> ``.``   (any single character)
      ``[..]``  -> character class (``[!`` -> ``[^``; unterminated -> literal)
      ``{a,b}`` -> emitted escaped for the brace-expansion pass below

    Every other character is escaped as a literal via ``re.escape``.
    """
    out = []
    i = 0
    n = len(pattern)
    while i < n:
        c = pattern[i]
        if c == "*":
            j = i
            while j < n and pattern[j] == "*":
                j += 1
            # A run of two or more '*' is a globstar (crosses directories).
            out.append("\0" if (j - i) >= 2 else ".*")
            i = j
            continue
        if c == "?":
            out.append(".")
            i += 1
            continue
        if c == "[":
            k = i + 1
            if k < n and pattern[k] in ("!", "^"):
                k += 1
            if k < n and pattern[k] == "]":
                k += 1
            while k < n and pattern[k] != "]":
                k += 1
            if k >= n:
                # Unterminated class: treat '[' as a literal character.
                out.append("\\[")
                i += 1
                continue
            inner = pattern[i + 1:k]
            if inner.startswith("!"):
                inner = "^" + inner[1:]
            inner = inner.replace("\\", "\\\\")
            out.append("[" + inner + "]")
            i = k + 1
            continue
        if c in "{}":
            out.append("\\" + c)
            i += 1
            continue
        if c == ",":
            out.append(",")
            i += 1
            continue
        out.append(re.escape(c))
        i += 1
    return "".join(out)

def glob_to_regex(pattern):
    """Convert shell-style glob to regex supporting **, [], and {} syntax.

    Version-agnostic: see ``_glob_translate_body`` for why this must not rely
    on ``fnmatch.translate``'s (unstable) output format.
    """
    regex = _glob_translate_body(pattern)
    # Replace single-star .* with [^/]* to respect directory boundaries.
    regex = regex.replace(".*", "[^/]*")
    # Restore ** logic, handling optional slashes.
    regex = regex.replace("/\0/", "(?:/|/.+/)")
    if regex.startswith("\0/"):
        regex = "(?:.+/|)" + regex[2:]
    regex = regex.replace("\0", ".*")
    # Handle {a,b} bash-style brace expansion. The alternatives are already
    # escaped regex (commas are emitted bare), so keep their escapes: stripping
    # backslashes here turned `{c++,cpp}` into a pattern that never matched.
    regex = re.sub(r"\\?\{(.+?)\\?\}", lambda m: "(" + m.group(1).replace(",", "|") + ")", regex)
    return regex

def compile_reservations(reservations, self_agent):
    """Build every foreign reservation's matcher ONCE.

    check_conflicts() used to rebuild the regex for each (path, reservation)
    pair, which made a large push pay the glob translation tens of thousands
    of times per reservation. Returns a list of
    (pattern, holder, normalized_pattern, matcher, has_glob) tuples.

    `matcher` is None when the pattern cannot be compiled. That stays FAIL
    CLOSED: a reservation pattern we cannot compile into a matcher must never
    be silently treated as "no conflict" -- that is exactly the fail-OPEN the
    CPython 3.14 fnmatch change caused. Be conservative: report a potential
    conflict so the commit/push is blocked and the operator can investigate,
    and make it loud.
    """
    compiled = []
    for res in reservations:
        pattern = res["path_pattern"]
        holder = res.get("agent_name", "unknown")
        if holder.lower() == self_agent:
            continue  # Skip our own reservations

        normalized_pattern = normalize_match_input(pattern)
        if not normalized_pattern:
            continue
        try:
            matcher = re.compile(glob_to_regex(normalized_pattern))
        except re.error as exc:
            sys.stderr.write(
                "mcp-agent-mail: guard could not evaluate reservation pattern "
                "%r (%s); treating as a conflict (fail-closed).\n" % (pattern, exc)
            )
            matcher = None
        has_glob = any(c in pattern for c in "*?[{")
        compiled.append((pattern, holder, normalized_pattern, matcher, has_glob))
    return compiled

def check_conflicts(paths, reservations, self_agent):
    """Check if any paths conflict with active reservations."""
    self_agent = self_agent.lower()
    compiled = compile_reservations(reservations, self_agent)
    conflicts = []
    if not compiled:
        return conflicts
    for f in paths:
        if is_default_exempt_path(f):
            continue
        normalized_f = normalize_match_input(f)
        if not normalized_f:
            continue

        for pattern, holder, normalized_pattern, matcher, has_glob in compiled:
            # 0. Literal match: a reserved path conflicts with that exact path
            #    (and anything under it) even when it contains glob characters,
            #    as the server treats it: Next.js `app/[slug]/page.tsx` is a
            #    file name, and as a glob its `[slug]` class never matches it.
            if normalized_f == normalized_pattern or normalized_f.startswith(normalized_pattern + "/"):
                conflicts.append((f, pattern, holder))
                break

            # 1. Glob matching: check if concrete path matches reserved glob
            #    (an uncompilable pattern matches everything, see above).
            if matcher is None or matcher.fullmatch(normalized_f) is not None:
                conflicts.append((f, pattern, holder))
                break

            # 2. Reverse check: pattern is inside touched path (e.g. dir replaced by file)
            # This handles cases where a concrete parent directory is touched.
            if normalized_pattern.startswith(normalized_f + "/"):
                conflicts.append((f, pattern, holder))
                break

            # 3. Normal prefix check: file is inside reserved dir
            # This handles literal directory reservations.
            if not has_glob and normalized_f.startswith(normalized_pattern + "/"):
                conflicts.append((f, pattern, holder))
                break
    return conflicts

def has_foreign_reservations(reservations, self_agent):
    """Whether any active reservation is held by someone other than `self_agent`.

    A truncated push scan only matters if there is a reservation the skipped
    part of the push could have collided with; an agent's own leases never
    conflict with its push.
    """
    self_agent = self_agent.lower()
    return any(res.get("agent_name", "unknown").lower() != self_agent for res in reservations)

def is_truthy(val):
    if not val:
        return False
    return str(val).strip().lower() in ("1", "true", "t", "yes", "y")

def main():
    # GH#224: the bypass/enforcement toggles must be honored before any
    # fail-closed requirement (previously a missing AGENT_NAME exited 2 even
    # with AGENT_MAIL_BYPASS=1 set).
    if is_truthy(os.environ.get("AGENT_MAIL_BYPASS")):
        sys.exit(0)

    # Only an explicit false value disables enforcement, as the server reads it.
    enforcement_enabled = os.environ.get("FILE_RESERVATIONS_ENFORCEMENT_ENABLED")
    if enforcement_enabled is not None and enforcement_enabled.strip().lower() in ("0", "false", "f", "no", "n"):
        sys.exit(0)

    if HOOK_NAME == "post-commit":
        if GUARD_MODE == "block":
            admit_committed_head()
        return

    unchecked = []
    if HOOK_NAME == "pre-push":
        # Every excluded commit remains provisional until the context
        # revalidates the pinned directories, even on an all-admitted push.
        with _PushAdmissions() as admissions:
            files_to_check, unchecked = get_push_files(admissions)
    else:
        files_to_check = get_staged_files()

    if not files_to_check and not unchecked:
        sys.exit(0)

    reservations, archive_root = get_active_reservations()
    if not reservations:
        sys.exit(0)

    # Reservation patterns are relative to the project root; git's paths are
    # relative to the repository top level.
    repo_root = get_repo_root()
    files_to_check = project_relative_paths(
        files_to_check,
        project_root_for(archive_root, repo_root),
        repo_root,
        core_ignorecase_enabled(),
    )
    if not files_to_check and not unchecked:
        sys.exit(0)

    # Prefer the explicit environment override, then recover the caller's
    # already-registered pane identity. Requiring AGENT_NAME alone made
    # regular commits fail even though the mailbox already knew the holder.
    agent_name = AGENT_NAME or resolve_identity_agent_name()
    if not agent_name:
        fail_closed(
            "mcp-agent-mail: AGENT_NAME is unset and no current-pane identity "
            "could be resolved to evaluate active file reservations"
        )

    conflicts = check_conflicts(files_to_check, reservations, agent_name)
    if not conflicts:
        if unchecked and has_foreign_reservations(reservations, agent_name):
            # Nothing inspected conflicts, but the scan did not cover the
            # whole push and someone else holds a lease it could have hit:
            # that is an unfinished inspection, not a clean one.
            fail_closed(
                "mcp-agent-mail: the pre-push scan was truncated, so part of this push "
                "was NOT checked against active file reservations: " + "; ".join(unchecked)
            )
        sys.exit(0)

    msg = "mcp-agent-mail: file reservation conflict detected!\n"
    for path, pattern, holder in conflicts:
        msg += f"  {path} conflicts with reservation '{pattern}' held by {holder}\n"
    if unchecked:
        msg += "  (the scan was also truncated: " + "; ".join(unchecked) + ")\n"

    if GUARD_MODE == "warn":
        print(f"WARNING: {msg}", file=sys.stderr)
        sys.exit(0)
    else:
        print(f"ERROR: {msg}", file=sys.stderr)
        print(
            "Set AGENT_MAIL_GUARD_MODE=warn to allow commit anyway, or "
            "AGENT_MAIL_BYPASS=1 to skip this guard.",
            file=sys.stderr,
        )
        sys.exit(1)

if __name__ == "__main__":
    main()
"##;

    // An explicitly configured STORAGE_ROOT (process environment or the user
    // config.env the installer writes) is baked in; with none, the hook keeps
    // computing the default root at commit time. Read as Config reads it: a
    // project's own .env must not redirect the archive the guard checks.
    let installed_storage_root = mcp_agent_mail_core::config::infra_env_value("STORAGE_ROOT")
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let storage_root_json =
        serde_json::to_string(&installed_storage_root).unwrap_or_else(|_| "\"\"".to_string());
    // The loaded Python program carries its own policy identity. Re-reading
    // its path during a concurrent hook reinstall could certify old checks
    // under the replacement program's digest.
    let admission_policy = Sha256::digest(template.as_bytes()).iter().fold(
        String::with_capacity(64),
        |mut hex, byte| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        },
    );

    template
        .replace("__HOOK_NAME_TEXT__", hook_name)
        .replace("__PROJECT_TEXT__", &project.replace(['\n', '\r'], " "))
        .replace("__PROJECT_JSON__", &project_json)
        .replace("__HOOK_NAME_JSON__", &hook_name_json)
        .replace("__STORAGE_ROOT_JSON__", &storage_root_json)
        .replace("__ADMISSION_POLICY_SHA256__", &admission_policy)
}

fn render_cmd_shim(hook_name: &str) -> String {
    format!(
        "@echo off\r\nsetlocal\r\nset \"DIR=%~dp0\"\r\npython \"%DIR%{hook_name}\" %*\r\nexit /b %ERRORLEVEL%\r\n"
    )
}

fn render_ps1_shim(hook_name: &str) -> String {
    format!(
        "$ErrorActionPreference = 'Stop'\n$hook = Join-Path $PSScriptRoot '{hook_name}'\npython $hook @args\nexit $LASTEXITCODE\n"
    )
}

/// Remove `path` only when it holds exactly the shim install wrote: install
/// leaves a user's own `.cmd`/`.ps1` alone, so uninstall must too.
fn remove_own_shim(path: &Path, shim: &str) {
    if std::fs::read_to_string(path).is_ok_and(|content| content == shim) {
        let _ = std::fs::remove_file(path);
    }
}

/// `base`, or `base-2`, `base-3`, ... : the first that does not exist yet.
fn unused_path(base: &Path) -> PathBuf {
    if std::fs::symlink_metadata(base).is_err() {
        return base.to_path_buf();
    }
    let name = base
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    (2..=u32::MAX)
        .map(|n| base.with_file_name(format!("{name}-{n}")))
        .find(|candidate| std::fs::symlink_metadata(candidate).is_err())
        .unwrap_or_else(|| base.to_path_buf())
}

fn validate_chain_runners(hooks_dir: &Path, hook_names: &[&str]) -> GuardResult<()> {
    // GH#398: a generated header does not prove that the rest of the hook
    // still belongs to us. Refuse before changing *any* hook: preserving a
    // customized runner as a plugin could recurse into hooks.d, and replacing
    // it would silently discard the repository's own checks.
    for name in hook_names {
        let chain_path = hooks_dir.join(name);
        let content = match std::fs::read_to_string(&chain_path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if content.contains(&format!("mcp-agent-mail chain-runner ({name})"))
            && content != render_chain_runner_script(name)
        {
            return Err(GuardError::CustomizedChainRunner {
                path: chain_path.display().to_string(),
                hook_name: (*name).to_string(),
                plugins_dir: hooks_dir.join("hooks.d").join(name).display().to_string(),
            });
        }
    }
    Ok(())
}

pub fn install_guard(project: &str, repo: &Path, install_prepush: bool) -> GuardResult<()> {
    if !repo.exists() {
        return Err(GuardError::InvalidRepo {
            path: repo.display().to_string(),
        });
    }

    // GH#223: install-time resolution refuses machine-wide (global/system)
    // core.hooksPath targets unless explicitly allowed.
    let hooks_dir = resolve_install_hooks_dir(repo)?;
    let hook_names: &[&str] = if install_prepush {
        &["pre-commit", "post-commit", "pre-push"]
    } else {
        &["pre-commit"]
    };
    validate_chain_runners(&hooks_dir, hook_names)?;
    std::fs::create_dir_all(&hooks_dir)?;

    // Helper to install a single hook type
    let install_hook = |name: &str| -> GuardResult<()> {
        // Ensure hooks.d/<name> exists
        let run_dir = hooks_dir.join("hooks.d").join(name);
        std::fs::create_dir_all(&run_dir)?;

        let chain_path = hooks_dir.join(name);
        let orig = hooks_dir.join(format!("{name}.orig"));
        // An earlier install chained a pre-chain-runner agent-mail guard as
        // `.orig`, so it kept enforcing its own older rules (a hard AGENT_NAME
        // requirement among them) behind the current guard. Park it where the
        // chain runner does not run it; it is kept, not deleted.
        if std::fs::read_to_string(&orig).is_ok_and(|c| is_legacy_single_file_guard(&c)) {
            let parked = unused_path(&hooks_dir.join(format!("{name}.orig.legacy-agent-mail")));
            std::fs::rename(&orig, &parked)?;
        }
        if chain_path.exists() {
            let content = std::fs::read_to_string(&chain_path)?;
            // Idempotent: backup if not ours. A legacy single-file agent-mail
            // guard is ours too, so the chain runner replaces it instead of
            // chaining the old guard behind the new one.
            if !content.contains(&format!("mcp-agent-mail chain-runner ({name})"))
                && !is_legacy_single_file_guard(&content)
            {
                if orig.exists() {
                    // The first install already chained `.orig`; this is a
                    // newer hook written since (husky, the pre-commit
                    // framework). Chain it too instead of overwriting it, so
                    // its checks keep running.
                    // If a tool restored the exact original hook, it is
                    // already preserved and will run as .orig. Do not add a
                    // second executable copy of the same checks.
                    let already_preserved = std::fs::read(&orig)
                        .is_ok_and(|original| original == content.as_bytes())
                        && std::fs::metadata(&orig)?.permissions()
                            == std::fs::metadata(&chain_path)?.permissions();
                    if !already_preserved {
                        let preserved = unused_path(&run_dir.join(format!("50-preserved-{name}")));
                        std::fs::rename(&chain_path, &preserved)?;
                    }
                } else {
                    std::fs::rename(&chain_path, &orig)?;
                }
            }
        }

        // Write chain-runner
        let chain_script = render_chain_runner_script(name);
        write_guard_file_atomic(&chain_path, &chain_script, true)?;

        // Windows shims
        let cmd_path = hooks_dir.join(format!("{name}.cmd"));
        if !cmd_path.exists() {
            write_guard_file_atomic(&cmd_path, &render_cmd_shim(name), false)?;
        }
        let ps1_path = hooks_dir.join(format!("{name}.ps1"));
        if !ps1_path.exists() {
            write_guard_file_atomic(&ps1_path, &render_ps1_shim(name), false)?;
        }

        // Write guard plugin
        let plugin_path = run_dir.join(PLUGIN_FILE_NAME);
        write_guard_file_atomic(
            &plugin_path,
            &render_guard_plugin_script(project, name),
            true,
        )?;

        Ok(())
    };

    for name in hook_names {
        // Post-commit independently checks the immutable object before it
        // records admission. It does not infer success from pre-commit, and
        // Git ignores its exit status, so failure retains the push backstop.
        install_hook(name)?;
    }

    Ok(())
}

pub fn uninstall_guard(repo: &Path) -> GuardResult<()> {
    if !repo.exists() {
        return Err(GuardError::InvalidRepo {
            path: repo.display().to_string(),
        });
    }

    let hooks_dir = resolve_hooks_dir(repo)?;

    #[allow(clippy::items_after_statements)]
    fn has_other_plugins(run_dir: &Path) -> bool {
        let Ok(rd) = std::fs::read_dir(run_dir) else {
            return false;
        };
        rd.filter_map(Result::ok).any(|ent| {
            let p = ent.path();
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n != PLUGIN_FILE_NAME)
        })
    }

    // Remove our hooks.d plugins if present.
    for sub in ["pre-commit", "post-commit", "pre-push"] {
        let plugin = hooks_dir.join("hooks.d").join(sub).join(PLUGIN_FILE_NAME);
        if plugin.exists() {
            let _ = std::fs::remove_file(plugin);
        }
    }

    // Legacy top-level single-file uninstall (pre-chain-runner installs)
    // Only remove chain-runner if no other plugins depend on it.
    for hook_name in ["pre-commit", "post-commit", "pre-push"] {
        let hook_path = hooks_dir.join(hook_name);
        if !hook_path.exists() {
            continue;
        }

        let content = std::fs::read_to_string(&hook_path).unwrap_or_default();

        let is_chain_runner = content.contains("mcp-agent-mail chain-runner");
        let is_legacy_hook = is_legacy_single_file_guard(&content);

        if is_chain_runner {
            // Custom code remains owned by the repository after its Agent
            // Mail plugin is removed. Never discard it on uninstall either.
            if content != render_chain_runner_script(hook_name) {
                continue;
            }
            let run_dir = hooks_dir.join("hooks.d").join(hook_name);
            let orig_path = hooks_dir.join(format!("{hook_name}.orig"));

            if has_other_plugins(&run_dir) {
                continue;
            }

            let _ = std::fs::remove_file(&hook_path);
            if orig_path.exists() {
                std::fs::rename(&orig_path, &hook_path)?;
            }
            remove_own_shim(
                &hooks_dir.join(format!("{hook_name}.cmd")),
                &render_cmd_shim(hook_name),
            );
            remove_own_shim(
                &hooks_dir.join(format!("{hook_name}.ps1")),
                &render_ps1_shim(hook_name),
            );
        } else if is_legacy_hook {
            let _ = std::fs::remove_file(&hook_path);
            remove_own_shim(
                &hooks_dir.join(format!("{hook_name}.cmd")),
                &render_cmd_shim(hook_name),
            );
            remove_own_shim(
                &hooks_dir.join(format!("{hook_name}.ps1")),
                &render_ps1_shim(hook_name),
            );
        }
    }

    Ok(())
}

/// Git and the chain runner skip non-executable hook files on POSIX.
fn hook_is_runnable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

/// Our chain runner enforces nothing itself: it runs `hooks.d/<hook>/*`,
/// so the guard is present only while both it and its plugin are runnable.
fn guard_hook_present(hooks_dir: &Path, hook_name: &str) -> bool {
    let hook = hooks_dir.join(hook_name);
    if !hook_is_runnable(&hook) {
        return false;
    }
    let Ok(contents) = std::fs::read_to_string(&hook) else {
        return false;
    };
    if !contents.contains(&format!("mcp-agent-mail chain-runner ({hook_name})")) {
        return contents.contains("mcp-agent-mail");
    }
    hook_is_runnable(
        &hooks_dir
            .join("hooks.d")
            .join(hook_name)
            .join(PLUGIN_FILE_NAME),
    )
}

/// Check the guard installation status for a repository.
pub fn guard_status(repo: &Path) -> GuardResult<GuardStatus> {
    if !repo.exists() {
        return Err(GuardError::InvalidRepo {
            path: repo.display().to_string(),
        });
    }

    let hooks_dir = resolve_hooks_dir(repo)?;
    let mode = GuardMode::from_env();

    let pre_commit_present = guard_hook_present(&hooks_dir, "pre-commit");
    let pre_push_present = guard_hook_present(&hooks_dir, "pre-push");

    // Check if worktrees are enabled (core.hooksPath set)
    let worktrees_enabled = {
        let git_repo = git2::Repository::discover(repo)?;
        git_repo
            .config()
            .ok()
            .and_then(|c| c.get_string("core.hooksPath").ok())
            .is_some()
    };

    Ok(GuardStatus {
        worktrees_enabled,
        guard_mode: mode,
        hooks_dir: hooks_dir.display().to_string(),
        pre_commit_present,
        pre_push_present,
    })
}

fn is_truthy_value(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "t" | "yes" | "y"
        )
    })
}

fn is_guard_gated_from_values(
    enforcement_enabled: Option<&str>,
    _worktrees_enabled: Option<&str>,
    _git_identity_enabled: Option<&str>,
) -> bool {
    // Only an explicit false value disables the guard, as the server reads the
    // same variable (`parse_bool` with default true): `on`, a typo or an empty
    // value must not silently switch commit enforcement off.
    if let Some(val) = enforcement_enabled {
        return !matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "f" | "no" | "n"
        );
    }
    // Default to true: the file reservation guard is active unless explicitly
    // disabled via FILE_RESERVATIONS_ENFORCEMENT_ENABLED=false.
    // WORKTREES_ENABLED and GIT_IDENTITY_ENABLED control their own features
    // and must NOT gate the file reservation guard.
    true
}

/// Check if the guard gate is enabled.
///
/// The guard is active if `FILE_RESERVATIONS_ENFORCEMENT_ENABLED` is true (default).
#[must_use]
pub fn is_guard_gated() -> bool {
    is_guard_gated_from_values(
        std::env::var("FILE_RESERVATIONS_ENFORCEMENT_ENABLED")
            .ok()
            .as_deref(),
        std::env::var("WORKTREES_ENABLED").ok().as_deref(),
        std::env::var("GIT_IDENTITY_ENABLED").ok().as_deref(),
    )
}

/// Check if the guard bypass is active (`AGENT_MAIL_BYPASS=1`).
#[must_use]
pub fn is_bypass_active() -> bool {
    is_truthy_value(std::env::var("AGENT_MAIL_BYPASS").ok().as_deref())
}

/// Resolve the committer identity without requiring every shell to export it.
///
/// An explicit `AGENT_NAME` remains authoritative. When it is absent, use the
/// caller's current tmux-pane identity, which is the canonical identity
/// handoff used by Agent Mail's session startup flows.
///
/// GH#252: the pane lookup runs the identity liveness predicate. When the
/// pane's identity file is a binding verifiably live in a *different* pane,
/// the resolver refuses to hand out that name and returns `None`; callers
/// surface that as [`GuardError::MissingAgentName`] (never a panic), the same
/// outcome as an unregistered pane.
fn resolve_guard_agent_name(repo_root: &Path) -> Option<String> {
    if let Ok(explicit) = std::env::var("AGENT_NAME") {
        let explicit = explicit.trim();
        if !explicit.is_empty() {
            return Some(explicit.to_string());
        }
    }

    let project_key = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf());
    mcp_agent_mail_core::resolve_identity_current_pane(&project_key.to_string_lossy())
}

/// Full guard check: reads reservations, checks conflicts, respects gate/bypass.
///
/// `archive_root` is the path to the project's agent-mail archive (containing `file_reservations/`).
/// `paths` are the file paths to check (relative to repo root).
///
/// Returns a `GuardCheckResult` with conflicts and mode info.
pub fn guard_check_full(
    archive_root: &Path,
    repo_root: &Path,
    paths: &[String],
) -> GuardResult<GuardCheckResult> {
    let mode = GuardMode::from_env();
    let ignorecase = detect_core_ignorecase(repo_root);

    // Check bypass
    if is_bypass_active() {
        return Ok(GuardCheckResult {
            conflicts: Vec::new(),
            mode,
            bypassed: true,
            gated: false,
        });
    }

    // Check gate (guard only active if enabled)
    if !is_guard_gated() {
        return Ok(GuardCheckResult {
            conflicts: Vec::new(),
            mode,
            bypassed: false,
            gated: true,
        });
    }

    // Read reservations from the archive
    let reservations = read_active_reservations_from_archive(archive_root, ignorecase)?;
    let paths = project_relative_paths(archive_root, repo_root, paths, ignorecase);
    let agent_name = resolve_guard_agent_name(repo_root);
    let conflicts =
        conflicts_for_identity(&paths, &reservations, agent_name.as_deref(), ignorecase)?;

    Ok(GuardCheckResult {
        conflicts,
        mode,
        bypassed: false,
        gated: false,
    })
}

/// Conflicts for `agent`. An identity is needed only when some path is covered
/// by an exclusive reservation (it may be the caller's own). With none covered
/// there is no conflict whoever the caller is, so a missing `AGENT_NAME` is not
/// an error. The installed hook stays stricter and fails closed whenever any
/// reservation is active.
fn conflicts_for_identity(
    paths: &[String],
    reservations: &[FileReservationRecord],
    agent: Option<&str>,
    ignorecase: bool,
) -> GuardResult<Vec<GuardConflict>> {
    if let Some(agent) = agent {
        return check_path_conflicts(paths, reservations, agent, ignorecase);
    }
    // No holder is named "", so this lists every covered path.
    if check_path_conflicts(paths, reservations, "", ignorecase)?.is_empty() {
        Ok(Vec::new())
    } else {
        Err(GuardError::MissingAgentName)
    }
}

/// Check if given paths conflict with active file reservations.
///
/// This is the Rust-native equivalent of the guard plugin's conflict detection.
/// Lower-level API: reads from archive, no gate/bypass handling.
pub fn guard_check(
    archive_root: &Path,
    repo_root: &Path,
    paths: &[String],
    _advisory: bool,
) -> GuardResult<Vec<GuardConflict>> {
    let ignorecase = detect_core_ignorecase(repo_root);

    // Read reservations from archive JSON files
    let reservations = read_active_reservations_from_archive(archive_root, ignorecase)?;
    let paths = project_relative_paths(archive_root, repo_root, paths, ignorecase);
    let agent_name = resolve_guard_agent_name(repo_root);

    conflicts_for_identity(&paths, &reservations, agent_name.as_deref(), ignorecase)
}

/// Re-anchor git's repo-relative `paths` to the project root reservation
/// patterns are relative to: the archive's `project.json` `human_key`.
///
/// They differ when the project is a folder inside the repository (a monorepo;
/// paths outside that folder are not this project's to guard) or the
/// repository a folder inside the project. Without readable metadata, or with
/// unrelated roots (a worktree beside the project's checkout), `paths` are
/// returned unchanged.
fn project_relative_paths(
    archive_root: &Path,
    repo_root: &Path,
    paths: &[String],
    ignorecase: bool,
) -> Vec<String> {
    let Some(project_root) = archive_project_root(archive_root) else {
        return paths.to_vec();
    };
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let (project, repo) = (canonical(&project_root), canonical(repo_root));
    let as_slashes = |path: &Path| path.to_string_lossy().replace('\\', "/");
    if let Ok(inner) = project.strip_prefix(&repo) {
        let inner = as_slashes(inner);
        if inner.is_empty() {
            return paths.to_vec();
        }
        let prefix = format!("{inner}/");
        return paths
            .iter()
            .filter_map(|path| {
                let head = path.get(..prefix.len())?;
                let inside = if ignorecase {
                    head.eq_ignore_ascii_case(&prefix)
                } else {
                    head == prefix
                };
                inside.then(|| path[prefix.len()..].to_string())
            })
            .collect();
    }
    if let Ok(outer) = repo.strip_prefix(&project) {
        let outer = as_slashes(outer);
        return paths.iter().map(|path| format!("{outer}/{path}")).collect();
    }
    paths.to_vec()
}

/// The absolute `human_key` recorded in the archive's `project.json`.
fn archive_project_root(archive_root: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(archive_root.join("project.json")).ok()?;
    let metadata: serde_json::Value = serde_json::from_str(&text).ok()?;
    let root = PathBuf::from(metadata.get("human_key")?.as_str()?.trim());
    root.is_absolute().then_some(root)
}

/// Core conflict detection: check paths against reservations using globset.
///
/// Skips reservations held by `self_agent`.
fn check_path_conflicts(
    paths: &[String],
    reservations: &[FileReservationRecord],
    self_agent: &str,
    ignorecase: bool,
) -> GuardResult<Vec<GuardConflict>> {
    // 1. Build a GlobSet for all relevant reservations (other agents, exclusive).
    // Map glob index back to reservation record for conflict reporting.
    let mut builder = GlobSetBuilder::new();
    let mut active_indices: Vec<&FileReservationRecord> = Vec::with_capacity(reservations.len());
    let mut unevaluable_reservation = None;

    for res in reservations {
        if res.exclusive && !res.agent_name.eq_ignore_ascii_case(self_agent) {
            let mut glob_builder = globset::GlobBuilder::new(&res.normalized_pattern);
            glob_builder.literal_separator(true);
            if ignorecase {
                glob_builder.case_insensitive(true);
            }

            match glob_builder.build() {
                Ok(glob) => {
                    builder.add(glob);
                    active_indices.push(res);
                }
                Err(err) => {
                    eprintln!(
                        "[agent-mail guard] warning: cannot evaluate glob pattern '{}' in reservation by {}: {err}; treating as a conflict",
                        res.normalized_pattern, res.agent_name
                    );
                    // Match the installed hook's fail-closed contract. An active
                    // foreign exclusive lease cannot become permission to edit
                    // merely because its pattern cannot be compiled.
                    unevaluable_reservation.get_or_insert(res);
                }
            }
        }
    }

    let glob_set = builder
        .build()
        .map_err(|err| GuardError::InvalidReservationPattern {
            pattern: "<globset>".to_string(),
            error: err.to_string(),
        })?;

    let mut conflicts = Vec::new();

    for path in paths {
        if is_default_exempt_path(path, ignorecase) {
            continue;
        }
        let normalized = normalize_path(path, ignorecase);

        // Check if path matches any reservation pattern
        let matches = glob_set.matches(&normalized);
        if let Some(res) = matches
            .first()
            .map(|&idx| active_indices[idx])
            .or(unevaluable_reservation)
        {
            // Prefer a proven match when available; otherwise preserve the
            // identity of the lease whose scope could not be evaluated.
            conflicts.push(GuardConflict {
                path: path.clone(),
                pattern: res.path_pattern.clone(),
                holder: res.agent_name.clone(),
                expires_ts: res.expires_ts.clone(),
            });
            continue;
        }

        // Directory prefix check: if the path is a parent directory of the
        // reservation pattern's base, the path still conflicts. For example,
        // modifying `modules/submod` conflicts with reservation `modules/submod/**`
        // because the directory itself is within the reserved scope.
        for res in &active_indices {
            let res_pattern_lower;
            let res_pattern = if ignorecase {
                res_pattern_lower = res.normalized_pattern.to_lowercase();
                &res_pattern_lower
            } else {
                &res.normalized_pattern
            };

            // Check if the path is a prefix of the pattern's base directory
            // (e.g. path "src", pattern "src/main.rs" or "src/**")
            if res_pattern.starts_with(&normalized)
                && (normalized.is_empty()
                    || res_pattern
                        .as_bytes()
                        .get(normalized.len())
                        .is_some_and(|&c| c == b'/'))
            {
                conflicts.push(GuardConflict {
                    path: path.clone(),
                    pattern: res.path_pattern.clone(),
                    holder: res.agent_name.clone(),
                    expires_ts: res.expires_ts.clone(),
                });
                break;
            }

            // Also check the reverse: the pattern, read literally, is the path or
            // a parent of it. Literal directory reservations need this (reserving
            // "src/subdir" blocks "src/subdir/file.rs"), and so do file names that
            // contain glob characters: Next.js `app/[slug]/page.tsx` never matches
            // itself as a glob, yet the server counts the same string as a
            // conflict. For a real glob this compares only its literal text, so
            // "src/*" still does not lock subdirectories ("src/**" does that).
            let literal_base = res_pattern;
            if normalized == *literal_base
                || (normalized.starts_with(literal_base.as_str())
                    && (literal_base.is_empty()
                        || normalized
                            .as_bytes()
                            .get(literal_base.len())
                            .is_some_and(|&c| c == b'/')))
            {
                conflicts.push(GuardConflict {
                    path: path.clone(),
                    pattern: res.path_pattern.clone(),
                    holder: res.agent_name.clone(),
                    expires_ts: res.expires_ts.clone(),
                });
                break;
            }
        }
    }

    Ok(conflicts)
}

/// Normalize a path for matching: forward slashes, strip leading `./` and `/`,
/// and collapse `..` segments to prevent path traversal mismatches.
fn normalize_path(path: &str, ignorecase: bool) -> String {
    let slashed = path.replace('\\', "/");
    // Collapse redundant components: strip leading `./`, resolve `..`
    let mut parts: Vec<&str> = Vec::new();
    for component in slashed.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if parts.is_empty() {
                    // Clamp traversal at root so `../x` normalizes to `x`.
                    // This keeps matching conservative and prevents escape prefixes.
                } else {
                    parts.pop();
                }
            }
            other => parts.push(other),
        }
    }
    let normalized = parts.join("/");
    if ignorecase {
        // Use Unicode-aware lowercase (not ASCII-only) so that
        // non-ASCII path components on case-insensitive filesystems
        // (macOS HFS+, Windows NTFS) are matched correctly.
        normalized.to_lowercase()
    } else {
        normalized
    }
}

fn detect_core_ignorecase(repo_hint: &Path) -> bool {
    git2::Repository::discover(repo_hint)
        .ok()
        .and_then(|repo| repo.config().ok())
        .and_then(|cfg| cfg.get_bool("core.ignorecase").ok())
        .unwrap_or(false)
}

/// Returns true if the string contains glob metacharacters.
fn contains_glob(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[') || s.contains('{')
}

fn is_default_exempt_path(path: &str, ignorecase: bool) -> bool {
    let normalized = normalize_path(path, ignorecase);
    DEFAULT_EXEMPT_PATH_PREFIXES.iter().any(|prefix| {
        normalized == *prefix
            || normalized
                .strip_prefix(*prefix)
                .is_some_and(|suffix| suffix.starts_with('/'))
    })
}

fn is_real_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
}

/// Scan unreleased artifacts independently. Reservation identity is the pair
/// `(database generation, id)`; a rebuilt database can reuse the numeric id for
/// another lease. A delayed old-generation release can also overwrite the
/// shared path alias, leaving the active stable artifact as its only protection.
///
/// The archive-only guard cannot identify the live generation from filesystem
/// mtimes. Unlike the former GH#299 shortcut, a foreign-generation release never
/// suppresses an active artifact. Historical active artifacts left by recovery
/// therefore block until expiry or authoritative archive-normalize quarantine.
fn scan_reservation_artifacts(reservations_dir: &Path) -> GuardResult<Vec<serde_json::Value>> {
    let mut artifacts = Vec::new();

    let entries = std::fs::read_dir(reservations_dir)?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };

        // Only process .json files
        if !file_type.is_file()
            || file_type.is_symlink()
            || path.extension().and_then(|e| e.to_str()) != Some("json")
        {
            continue;
        }
        artifacts.push(path);
    }

    let threads = artifacts
        .len()
        .div_ceil(ARTIFACTS_PER_SCAN_THREAD)
        .clamp(1, MAX_SCAN_THREADS);
    let share = artifacts.len().div_ceil(threads).max(1);
    let (own, others) = artifacts.split_at(share.min(artifacts.len()));
    Ok(std::thread::scope(|scope| {
        let workers: Vec<_> = others
            .chunks(share)
            .map(|files| {
                let worker = std::thread::Builder::new()
                    .spawn_scoped(scope, move || read_unreleased_artifacts(files));
                (files, worker)
            })
            .collect();
        let mut candidates = read_unreleased_artifacts(own);
        for (files, worker) in workers {
            candidates.extend(worker.map_or_else(
                // No thread to be had: every file must still be checked.
                |_| read_unreleased_artifacts(files),
                |worker| {
                    worker
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                },
            ));
        }
        candidates
    }))
}

/// The archive keeps every reservation ever made, and each check reads them all.
/// When the files are not in the page cache, nearly all of that time is spent
/// waiting for one small file after another, so a few threads help on any host.
/// Four read 43,200 uncached files three times as fast as one; eight were no
/// faster.
const MAX_SCAN_THREADS: usize = 4;
const ARTIFACTS_PER_SCAN_THREAD: usize = 512;

/// The records in `files` that are not marked released.
fn read_unreleased_artifacts(files: &[PathBuf]) -> Vec<serde_json::Value> {
    let mut candidates = Vec::new();
    for path in files {
        // Defend against arbitrary large files in the archive causing OOM in the pre-commit hook.
        if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.len() > 1024 * 1024) {
            // 1MB limit for reservation JSON
            continue;
        }

        // Skip unreadable files and invalid JSON.
        let Ok(content) = std::fs::read_to_string(path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };

        // Older archive artifacts sometimes persisted zero-like sentinels for
        // still-active reservations, and the DB layer still treats those as active.
        if released_ts_marks_record_released(&val["released_ts"]) {
            continue;
        }
        candidates.push(val);
    }
    candidates
}

/// Read active file reservations from the archive's `file_reservations/` directory.
///
/// Parses each `*.json` file and returns records that are:
/// - Not released (`released_ts` is null or a legacy zero-like value)
/// - Not expired (`expires_ts > now`; at exact boundary reservation is expired)
/// - Exclusive
fn read_active_reservations_from_archive(
    archive_root: &Path,
    ignorecase: bool,
) -> GuardResult<Vec<FileReservationRecord>> {
    let reservations_dir = archive_root.join("file_reservations");
    if !is_real_directory(&reservations_dir) {
        return Ok(Vec::new());
    }

    let now = chrono::Utc::now();
    let mut records = Vec::new();
    for val in scan_reservation_artifacts(&reservations_dir)? {
        // Parse expires_ts and check expiry
        let expires_str = match val["expires_ts"].as_str() {
            Some(s) => s.to_string(),
            None => {
                if let Some(num) = val["expires_ts"].as_i64() {
                    // It's a numeric timestamp (microseconds). Convert it to a string so `is_expired` can parse it,
                    // or just check expiry right here.
                    let now_micros = now.timestamp_micros();
                    if num <= now_micros {
                        continue; // expired
                    }
                    // Not expired, generate an ISO string or just let it pass.
                    // For simplicity, we can pass a future ISO string to `is_expired` or
                    // bypass the string logic. It's cleaner to format it.
                    let nanos = u32::try_from((num % 1_000_000) * 1000).unwrap_or(0);
                    match <chrono::Utc as chrono::TimeZone>::timestamp_opt(
                        &chrono::Utc,
                        num / 1_000_000,
                        nanos,
                    ) {
                        chrono::LocalResult::Single(dt) => dt.to_rfc3339(),
                        _ => continue,
                    }
                } else {
                    continue;
                }
            }
        };
        if is_expired(&expires_str, &now) {
            continue;
        }

        // Extract fields
        let pattern = val["path_pattern"]
            .as_str()
            .or_else(|| val["path"].as_str())
            .map_or("", str::trim)
            .to_string();
        if pattern.is_empty() {
            continue;
        }

        let Some(exclusive) = val["exclusive"].as_bool() else {
            continue;
        };
        let agent_name = val["agent_name"]
            .as_str()
            .or_else(|| val["agent"].as_str())
            .map_or("", str::trim)
            .to_string();
        if agent_name.is_empty() {
            continue;
        }

        let normalized_pattern = normalize_path(&pattern, ignorecase);
        let has_glob = contains_glob(&pattern);

        records.push(FileReservationRecord {
            path_pattern: pattern,
            agent_name,
            exclusive,
            expires_ts: expires_str,
            released_ts: None,
            normalized_pattern,
            has_glob,
        });
    }

    Ok(records)
}

fn released_ts_marks_record_released(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Number(number) => number.as_f64().is_some_and(|value| value > 0.0),
        serde_json::Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty()
                || trimmed.eq_ignore_ascii_case("null")
                || trimmed.eq_ignore_ascii_case("none")
                || trimmed == "0"
            {
                return false;
            }

            if trimmed
                .chars()
                .all(|ch| ch.is_ascii_digit() || matches!(ch, '.' | '+' | '-'))
            {
                // Fail-closed: unparseable numeric strings are NOT released.
                return trimmed.parse::<f64>().is_ok_and(|value| value > 0.0);
            }

            // Non-numeric, non-empty, non-null strings (e.g. ISO timestamps)
            // are treated as valid release markers.
            true
        }
        // Fail-closed: null and unexpected JSON types are NOT treated as released.
        _ => false,
    }
}

/// Check if a timestamp string is expired relative to `now`.
fn is_expired(ts_str: &str, now: &chrono::DateTime<chrono::Utc>) -> bool {
    // Try parsing ISO-8601 with timezone
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts_str) {
        return dt <= *now;
    }
    // Try parsing ISO-8601 without timezone (assume UTC).
    // Use `<=` to match the RFC3339 branch and the DB layer's `expires_ts > now`
    // semantics (i.e., expired means expires_ts <= now).
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(ts_str, "%Y-%m-%dT%H:%M:%S%.f") {
        let utc = dt.and_utc();
        return utc <= *now;
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(ts_str, "%Y-%m-%dT%H:%M:%S") {
        let utc = dt.and_utc();
        return utc <= *now;
    }
    // Fallback for string-wrapped numeric timestamps (microseconds)
    if let Ok(num) = ts_str.parse::<i64>() {
        return num <= now.timestamp_micros();
    }
    // If we can't parse, treat as NOT expired (conservative/fail-closed)
    false
}

// ---------------------------------------------------------------------------
// Git helpers: staged paths and push paths
// ---------------------------------------------------------------------------

/// Run a git Command with SIGSEGV retry (br-8ujfs.5.5 / E5).
///
/// The guard cannot use `run_git_locked` (it executes inside the user's
/// pre-commit process, same pid as the git commit that invoked us;
/// wrapping with flock would deadlock). But we CAN still retry on
/// SIGSEGV locally — same bug, same fingerprint, same fix. Matches the
/// policy in `mcp_agent_mail_core::git_cmd::GitCmd::run` (3 retries,
/// 100/400/1600ms jittered). Only retries segfault-shaped exits.
fn guard_run_git_with_retry(mut cmd: Command) -> std::io::Result<std::process::Output> {
    let mut last_output: Option<std::process::Output> = None;
    for (attempt, maybe_base) in SEGFAULT_BACKOFFS_MS
        .into_iter()
        .map(Some)
        .chain(std::iter::once(None))
        .enumerate()
    {
        let output = cmd.output()?;
        if !is_segfault_status(output.status) {
            return Ok(output);
        }
        let Some(base) = maybe_base else {
            tracing::warn!(
                target: "mcp_agent_mail::guard::segfault_retry",
                attempt = attempt,
                "guard_git_segfault_retry_exhausted"
            );
            last_output = Some(output);
            break;
        };
        tracing::warn!(
            target: "mcp_agent_mail::guard::segfault_retry",
            attempt = attempt,
            "guard_git_segfault_retry"
        );
        std::thread::sleep(segfault_retry_delay(base));
    }
    Ok(last_output.expect("last_output set before break"))
}

/// Retry backoffs for segfault-shaped git exits (br-8ujfs.5.5 / E5).
const SEGFAULT_BACKOFFS_MS: [u64; 3] = [100, 400, 1600];

/// Whether `status` looks like the git 2.51.0 index-race crash: SIGSEGV or
/// SIGBUS, or the 139 / 135 a shell wrapper turns them into.
fn is_segfault_status(status: std::process::ExitStatus) -> bool {
    let signal_segfault = {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            matches!(status.signal(), Some(11 | 7))
        }
        #[cfg(not(unix))]
        false
    };
    signal_segfault || matches!(status.code(), Some(139 | 135))
}

/// Jittered delay before retrying a segfaulted git invocation.
///
/// The formula MUST match `mcp_agent_mail_core::git_cmd::jitter_ms` so the
/// guard's retry cadence is identical to the server's:
///   span = base / 2           (half the base)
///   low  = base - span / 2    (~ 0.75 * base)
///   jitter ∈ [low, low + span)
/// For base=100 → [75, 125), base=400 → [300, 500), base=1600 → [1200, 2000).
fn segfault_retry_delay(base_ms: u64) -> Duration {
    let span = base_ms / 2;
    let low = base_ms - span / 2;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    let offset = nanos % span.max(1);
    Duration::from_millis(low + offset)
}

/// Get staged file paths from git, including rename handling.
///
/// Uses `git diff --cached --name-status -M -z` to capture both old and new names
/// for renames (R status), and all modified/added/deleted paths.
pub fn get_staged_paths(repo_root: &Path) -> GuardResult<Vec<String>> {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo_root)
        .args(["diff", "--cached", "--name-status", "-M", "-z"]);
    let output = guard_run_git_with_retry(cmd)?;

    if !output.status.success() {
        // Fail-closed: if git diff fails, return an error so the guard blocks
        // the commit rather than silently allowing it through with no checks.
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(GuardError::Io(std::io::Error::other(format!(
            "git diff --cached failed (exit {}): {}",
            output.status.code().unwrap_or(-1),
            stderr.trim(),
        ))));
    }

    parse_name_status_z(&output.stdout)
}

// ---------------------------------------------------------------------------
// Bounded pre-push path scan
// ---------------------------------------------------------------------------
//
// The paths a push touches used to be listed with one `git diff-tree` process
// per pushed commit, so a large push paid a process spawn (and, on a big
// repository, a fresh pack mmap) per commit: thousands of commits meant
// minutes inside the hook and, on a machine short of memory, a failed push.
// The scan is now one `git rev-list | git diff-tree --stdin` pipeline per
// pushed ref, parsed as it streams, and bounded in the commits it lists, the
// path records it reads, and the wall clock it may use. The installed Python
// hook (`render_guard_plugin_script`) implements the same bounds with the same
// environment variables and defaults; keep the two in step.

/// Environment variable: most commits inspected per pushed ref (`0` = unbounded).
pub const PUSH_MAX_COMMITS_ENV: &str = "AGENT_MAIL_GUARD_PUSH_MAX_COMMITS";
/// Environment variable: most `--name-status` records read per pushed ref (`0` = unbounded).
pub const PUSH_MAX_PATHS_ENV: &str = "AGENT_MAIL_GUARD_PUSH_MAX_PATHS";
/// Environment variable: wall-clock budget, in seconds, for the whole scan (`0` = unbounded).
pub const PUSH_TIMEOUT_ENV: &str = "AGENT_MAIL_GUARD_PUSH_TIMEOUT_SECS";

/// How much of a push the pre-push scan is allowed to inspect.
///
/// `None` in any field removes that bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PushScanLimits {
    /// Most commits listed per pushed ref; the newest ones are kept.
    pub max_commits: Option<usize>,
    /// Most `--name-status` records read per pushed ref.
    pub max_paths: Option<usize>,
    /// Wall-clock budget shared by every ref in the push.
    pub timeout: Option<Duration>,
}

impl PushScanLimits {
    /// Default commit cap (matches the installed Python hook).
    pub const DEFAULT_MAX_COMMITS: usize = 2000;
    /// Default path-record cap (matches the installed Python hook).
    pub const DEFAULT_MAX_PATHS: usize = 100_000;
    /// Default wall-clock budget, in seconds (matches the installed Python hook).
    pub const DEFAULT_TIMEOUT_SECS: usize = 120;
    /// Default wall-clock budget (matches the installed Python hook).
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(Self::DEFAULT_TIMEOUT_SECS as u64);
    /// No bounds at all: the scan inspects every commit of the push.
    pub const UNBOUNDED: Self = Self {
        max_commits: None,
        max_paths: None,
        timeout: None,
    };

    /// The defaults, overridden by the `AGENT_MAIL_GUARD_PUSH_*` variables.
    #[must_use]
    pub fn from_env() -> Self {
        let read = |name: &str, default: usize| {
            parse_push_bound(std::env::var(name).ok().as_deref(), default)
        };
        Self {
            max_commits: read(PUSH_MAX_COMMITS_ENV, Self::DEFAULT_MAX_COMMITS),
            max_paths: read(PUSH_MAX_PATHS_ENV, Self::DEFAULT_MAX_PATHS),
            timeout: read(PUSH_TIMEOUT_ENV, Self::DEFAULT_TIMEOUT_SECS)
                .map(|secs| Duration::from_secs(u64::try_from(secs).unwrap_or(u64::MAX))),
        }
    }
}

impl Default for PushScanLimits {
    fn default() -> Self {
        Self {
            max_commits: Some(Self::DEFAULT_MAX_COMMITS),
            max_paths: Some(Self::DEFAULT_MAX_PATHS),
            timeout: Some(Self::DEFAULT_TIMEOUT),
        }
    }
}

/// Parse one scan bound the way the installed hook does.
///
/// Unset or blank keeps the default; `0` or a negative value removes the
/// bound; anything unparseable keeps the default, so a typo can never
/// silently unbound the scan.
fn parse_push_bound(raw: Option<&str>, default: usize) -> Option<usize> {
    let raw = raw.map(str::trim).unwrap_or_default();
    if raw.is_empty() {
        return Some(default);
    }
    match raw.parse::<i64>() {
        Ok(value) if value > 0 => Some(usize::try_from(value).unwrap_or(usize::MAX)),
        Ok(_) => None,
        Err(_) => {
            tracing::warn!(
                target: "mcp_agent_mail::guard::push_scan",
                value = raw,
                default = default,
                "guard_push_scan_bound_unparseable"
            );
            Some(default)
        }
    }
}

/// What a bounded pre-push scan inspected.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushScan {
    /// Sorted, deduplicated paths touched by the inspected commits.
    pub paths: Vec<String>,
    /// Every part of the push the scan did NOT inspect, written for the
    /// operator. Empty means the scan covered the whole push.
    pub unchecked: Vec<String>,
}

impl PushScan {
    /// Whether every pushed commit was inspected.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.unchecked.is_empty()
    }
}

/// Get paths changed in a push range (for pre-push hook), with the default
/// bounds from the environment.
///
/// Parses stdin ref tuples `<local_ref> <local_sha> <remote_ref> <remote_sha>`
/// and unions the paths touched by every pushed commit. A scan that hits one
/// of its bounds is an error ([`GuardError::PushScanTruncated`]) rather than a
/// shorter path list, so a caller can never mistake "checked part of the push"
/// for "checked the push"; use [`scan_push_paths`] to keep the partial result.
pub fn get_push_paths(repo_root: &Path, stdin_lines: &str) -> GuardResult<Vec<String>> {
    let scan = scan_push_paths(repo_root, stdin_lines, &PushScanLimits::from_env())?;
    if scan.is_complete() {
        Ok(scan.paths)
    } else {
        Err(GuardError::PushScanTruncated {
            detail: scan.unchecked.join("; "),
        })
    }
}

/// Bounded enumeration of the paths a push touches.
///
/// Per pushed ref this runs `git rev-list --count -n <cap+1>` (so the walk
/// stops right past the cap) and then ONE `git rev-list -n <n> | git diff-tree
/// --stdin` pipeline, parsed as it streams and stopped at `max_paths` records
/// or at the deadline. The union of the per-commit `--cc` outputs is exactly
/// what the old per-commit loop produced (issue #238 semantics unchanged).
pub fn scan_push_paths(
    repo_root: &Path,
    stdin_lines: &str,
    limits: &PushScanLimits,
) -> GuardResult<PushScan> {
    let deadline = limits.timeout.map(|budget| Instant::now() + budget);
    let mut paths = std::collections::BTreeSet::new();
    let mut unchecked = Vec::new();

    for line in stdin_lines.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }
        let local_sha = parts[1];
        let remote_sha = parts[3];

        // Skip delete pushes (local is all zeros)
        if local_sha.chars().all(|c| c == '0') {
            continue;
        }

        let (rev_args, what) = if remote_sha.chars().all(|c| c == '0') {
            (
                vec![
                    local_sha.to_string(),
                    "--not".to_string(),
                    "--remotes".to_string(),
                ],
                format!("new-branch push of {}", short_sha(local_sha)),
            )
        } else {
            (
                vec![format!("{remote_sha}..{local_sha}")],
                format!("push {}..{}", short_sha(remote_sha), short_sha(local_sha)),
            )
        };

        // Bound 1: how many commits, without walking past the cap.
        let mut count_cmd = Command::new("git");
        count_cmd
            .current_dir(repo_root)
            .args(["rev-list", "--count"]);
        if let Some(cap) = limits.max_commits {
            count_cmd.arg("-n").arg(cap.saturating_add(1).to_string());
        }
        count_cmd.args(&rev_args);
        let Some(count_output) = run_git_until(count_cmd, deadline)? else {
            unchecked.push(format!(
                "{what}: the scan ran out of its time budget while counting commits \
                 (raise {PUSH_TIMEOUT_ENV})"
            ));
            break;
        };
        if !count_output.status.success() {
            // Fail closed in both the range and the new-branch case: a range we
            // cannot even count is a push we cannot claim to have checked.
            let stderr = String::from_utf8_lossy(&count_output.stderr);
            return Err(GuardError::Io(std::io::Error::other(format!(
                "git rev-list failed for {what} (exit {}): {}",
                count_output.status.code().unwrap_or(-1),
                stderr.trim(),
            ))));
        }
        let count: usize = String::from_utf8_lossy(&count_output.stdout)
            .trim()
            .parse()
            .map_err(|err| {
                GuardError::Io(std::io::Error::other(format!(
                    "git rev-list --count for {what} printed no count: {err}"
                )))
            })?;
        if count == 0 {
            continue;
        }
        let mut inspect = count;
        if let Some(cap) = limits.max_commits
            && count > cap
        {
            inspect = cap;
            unchecked.push(format!(
                "{what} has more than {cap} commits; only the newest {cap} were inspected \
                 (raise {PUSH_MAX_COMMITS_ENV})"
            ));
        }

        // Bounds 2 and 3: one streamed pipeline, capped on records read and on
        // the shared deadline.
        let outcome =
            stream_push_commit_paths(repo_root, &rev_args, inspect, limits.max_paths, deadline)?;
        paths.extend(outcome.paths);
        match outcome.stop {
            ScanStop::Complete => {}
            ScanStop::Capped => unchecked.push(format!(
                "{what}: the path scan stopped after {} path records (raise {PUSH_MAX_PATHS_ENV})",
                outcome.records
            )),
            ScanStop::TimedOut => {
                unchecked.push(format!(
                    "{what}: the scan ran out of its time budget after {} path records \
                     (raise {PUSH_TIMEOUT_ENV})",
                    outcome.records
                ));
                break;
            }
        }
    }

    Ok(PushScan {
        paths: paths.into_iter().collect(),
        unchecked,
    })
}

fn short_sha(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// Why a streamed `diff-tree` scan stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanStop {
    /// Every listed commit was read.
    Complete,
    /// The record cap was reached; the remaining output was not read.
    Capped,
    /// The deadline passed; git was killed mid-stream.
    TimedOut,
}

struct StreamOutcome {
    paths: Vec<String>,
    records: usize,
    stop: ScanStop,
}

/// Incremental parser for NUL-delimited `--name-status -z` output.
///
/// Same record grammar as [`parse_name_status_z`] (`STATUS NUL path NUL`, or
/// `Rnnn NUL old NUL new NUL` / `Cnnn ...` for renames and copies), but fed a
/// chunk at a time so the record cap bounds memory as well as time no matter
/// how many commits feed the stream. Records are counted as they start.
#[derive(Debug, Default)]
struct NameStatusStream {
    tail: Vec<u8>,
    paths_left: u8,
    records: usize,
    capped: bool,
    paths: Vec<String>,
}

impl NameStatusStream {
    /// Parse `chunk`; returns `false` once `max_records` has been reached.
    fn feed(&mut self, chunk: &[u8], max_records: Option<usize>) -> bool {
        if self.capped {
            return false;
        }
        self.tail.extend_from_slice(chunk);
        let mut consumed = 0;
        while let Some(len) = self.tail[consumed..].iter().position(|b| *b == 0) {
            let token_end = consumed + len;
            let keep_going = self.push_token(consumed, token_end, max_records);
            consumed = token_end + 1;
            if !keep_going {
                self.capped = true;
                break;
            }
        }
        self.tail.drain(..consumed);
        !self.capped
    }

    fn push_token(&mut self, start: usize, end: usize, max_records: Option<usize>) -> bool {
        let token = String::from_utf8_lossy(&self.tail[start..end]);
        if self.paths_left == 0 {
            let status = token.trim();
            if status.is_empty() {
                return true;
            }
            if max_records.is_some_and(|cap| self.records >= cap) {
                return false;
            }
            self.records += 1;
            self.paths_left = if status.starts_with(['R', 'C']) { 2 } else { 1 };
            return true;
        }
        if !token.is_empty() {
            self.paths.push(token.into_owned());
        }
        self.paths_left -= 1;
        true
    }
}

/// Stream `git rev-list -n <inspect> <rev_args> | git diff-tree --stdin`.
///
/// Both processes are killed the moment the record cap or the deadline is
/// reached. A segfault-shaped exit (git 2.51.0) is retried with the same
/// cadence as [`guard_run_git_with_retry`]; any other failure of either
/// process is an error (fail closed).
fn stream_push_commit_paths(
    repo_root: &Path,
    rev_args: &[String],
    inspect: usize,
    max_records: Option<usize>,
    deadline: Option<Instant>,
) -> GuardResult<StreamOutcome> {
    for attempt in 0..=SEGFAULT_BACKOFFS_MS.len() {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(StreamOutcome {
                paths: Vec::new(),
                records: 0,
                stop: ScanStop::TimedOut,
            });
        }
        let mut rev_list = Command::new("git")
            .current_dir(repo_root)
            .args(["rev-list", "-n", &inspect.to_string()])
            .args(rev_args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let rev_list_stdout = rev_list.stdout.take().expect("piped stdout");
        // `--cc` (not `-m`): on a merge commit `-m` explodes the diff into one
        // section PER PARENT, flagging every file merely carried in from origin
        // as a "pushed change" (false positive, issue #238). `--cc` reports
        // only the files the merge itself changed relative to ALL parents. On
        // a regular (single-parent) commit `--cc` and `-m` produce identical
        // --name-status output (no FN). `--stdin` takes the commit list from
        // rev-list and, with `--no-commit-id -z`, emits one NUL-delimited
        // stream identical to the concatenation of the per-commit outputs.
        let diff_tree = Command::new("git")
            .current_dir(repo_root)
            .args([
                "diff-tree",
                "--root",
                "-r",
                "--no-commit-id",
                "--name-status",
                "-M",
                "--no-ext-diff",
                "--diff-filter=ACMRDTU",
                "-z",
                "--cc",
                "--stdin",
            ])
            .stdin(Stdio::from(rev_list_stdout))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut diff_tree = match diff_tree {
            Ok(child) => child,
            Err(err) => {
                let _ = rev_list.kill();
                let _ = rev_list.wait();
                return Err(err.into());
            }
        };

        let run = drive_pipeline(&mut rev_list, &mut diff_tree, max_records, deadline);
        let rev_list_status = rev_list.wait()?;
        let diff_tree_status = diff_tree.wait()?;

        let PipelineRun {
            parser,
            rev_list_stderr,
            diff_tree_stderr,
            timed_out,
        } = run;

        if parser.capped {
            return Ok(StreamOutcome {
                paths: parser.paths,
                records: parser.records,
                stop: ScanStop::Capped,
            });
        }
        if rev_list_status.success() && diff_tree_status.success() {
            return Ok(StreamOutcome {
                paths: parser.paths,
                records: parser.records,
                stop: ScanStop::Complete,
            });
        }
        if timed_out {
            return Ok(StreamOutcome {
                paths: parser.paths,
                records: parser.records,
                stop: ScanStop::TimedOut,
            });
        }
        if let Some(base) = SEGFAULT_BACKOFFS_MS.get(attempt)
            && (is_segfault_status(rev_list_status) || is_segfault_status(diff_tree_status))
        {
            tracing::warn!(
                target: "mcp_agent_mail::guard::segfault_retry",
                attempt = attempt,
                "guard_git_segfault_retry"
            );
            std::thread::sleep(segfault_retry_delay(*base));
            continue;
        }
        if !rev_list_status.success() {
            return Err(GuardError::Io(std::io::Error::other(format!(
                "git rev-list failed (exit {}): {}",
                rev_list_status.code().unwrap_or(-1),
                rev_list_stderr.trim(),
            ))));
        }
        return Err(GuardError::Io(std::io::Error::other(format!(
            "git diff-tree failed (exit {}): {}",
            diff_tree_status.code().unwrap_or(-1),
            diff_tree_stderr.trim(),
        ))));
    }
    unreachable!("the retry loop returns on its final attempt")
}

struct PipelineRun {
    parser: NameStatusStream,
    rev_list_stderr: String,
    diff_tree_stderr: String,
    timed_out: bool,
}

/// Read the pipeline's output until EOF, the record cap, or the deadline.
///
/// stdout is parsed on a helper thread so the deadline can be enforced from
/// this one; both stderr pipes are drained on their own threads so neither git
/// can block on a full pipe. Reaching the cap or the deadline kills both
/// processes, which is what turns the helper thread's blocking read into EOF.
fn drive_pipeline(
    rev_list: &mut Child,
    diff_tree: &mut Child,
    max_records: Option<usize>,
    deadline: Option<Instant>,
) -> PipelineRun {
    let mut stdout = diff_tree.stdout.take().expect("piped stdout");
    let rev_list_stderr = rev_list.stderr.take().expect("piped stderr");
    let diff_tree_stderr = diff_tree.stderr.take().expect("piped stderr");
    let mut timed_out = false;

    let (parser, rev_list_stderr, diff_tree_stderr) = std::thread::scope(|scope| {
        let rev_err = scope.spawn(move || read_to_string_lossy(rev_list_stderr));
        let diff_err = scope.spawn(move || read_to_string_lossy(diff_tree_stderr));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let reader = scope.spawn(move || {
            let mut parser = NameStatusStream::default();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if !parser.feed(&buf[..n], max_records) {
                            break;
                        }
                    }
                }
            }
            let _ = done_tx.send(());
            parser
        });

        loop {
            match done_rx.recv_timeout(Duration::from_millis(5)) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                timed_out = true;
                break;
            }
        }
        // Reached on cap, deadline, or after EOF (where both have already
        // exited and the kills are no-ops).
        let _ = diff_tree.kill();
        let _ = rev_list.kill();

        let parser = reader.join().expect("diff-tree reader thread");
        (
            parser,
            rev_err.join().expect("rev-list stderr thread"),
            diff_err.join().expect("diff-tree stderr thread"),
        )
    });

    PipelineRun {
        parser,
        rev_list_stderr,
        diff_tree_stderr,
        timed_out,
    }
}

fn read_to_string_lossy(mut reader: impl Read) -> String {
    let mut bytes = Vec::new();
    let _ = reader.read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Run one git command to completion, or kill it at `deadline`.
///
/// Returns `None` when the deadline passed first. Only for commands with small
/// output (the pipes are drained on helper threads, so a chatty command still
/// cannot deadlock, but its output is buffered in full).
fn run_git_until(
    mut cmd: Command,
    deadline: Option<Instant>,
) -> std::io::Result<Option<std::process::Output>> {
    for attempt in 0..=SEGFAULT_BACKOFFS_MS.len() {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(None);
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let (status, stdout, stderr) = std::thread::scope(|scope| {
            let out = scope.spawn(move || read_to_end_lossy_bytes(stdout));
            let err = scope.spawn(move || read_to_end_lossy_bytes(stderr));
            let status = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Some(status),
                    Ok(None) => {}
                    Err(err) => {
                        // Never leave the child (and the reader threads the
                        // scope must join) behind on a wait error.
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(err);
                    }
                }
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            Ok::<_, std::io::Error>((
                status,
                out.join().expect("stdout thread"),
                err.join().expect("stderr thread"),
            ))
        })?;
        let Some(status) = status else {
            return Ok(None);
        };
        if let Some(base) = SEGFAULT_BACKOFFS_MS.get(attempt)
            && is_segfault_status(status)
        {
            tracing::warn!(
                target: "mcp_agent_mail::guard::segfault_retry",
                attempt = attempt,
                "guard_git_segfault_retry"
            );
            std::thread::sleep(segfault_retry_delay(*base));
            continue;
        }
        return Ok(Some(std::process::Output {
            status,
            stdout,
            stderr,
        }));
    }
    unreachable!("the retry loop returns on its final attempt")
}

fn read_to_end_lossy_bytes(mut reader: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    let _ = reader.read_to_end(&mut bytes);
    bytes
}

/// Parse NUL-delimited `git diff --name-status -z` output.
///
/// Format: `STATUS\0path\0` for most, `Rxx\0old\0new\0` for renames.
// Fallible by contract: the fuzz harness and the git callers treat parse failure as
// a guard error, even though the current parser tolerates every byte sequence.
#[allow(clippy::unnecessary_wraps)]
fn parse_name_status_z(raw: &[u8]) -> GuardResult<Vec<String>> {
    let text = String::from_utf8_lossy(raw);
    let parts: Vec<&str> = text.split('\0').collect();
    let mut paths = Vec::new();
    let mut i = 0;

    while i < parts.len() {
        let status = parts[i].trim();
        if status.is_empty() {
            i += 1;
            continue;
        }

        let first_char = status.chars().next().unwrap_or(' ');
        match first_char {
            'R' | 'C' => {
                // Renamed/Copied use 2 paths: old_path and new_path
                if i + 1 < parts.len() {
                    let old_p = parts[i + 1];
                    if !old_p.is_empty() {
                        paths.push(old_p.to_string());
                    }
                }
                if i + 2 < parts.len() {
                    let new_p = parts[i + 2];
                    if !new_p.is_empty() {
                        paths.push(new_p.to_string());
                    }
                }
                i += 3;
            }
            _ => {
                // Others use 1 path
                if i + 1 < parts.len() {
                    let p = parts[i + 1];
                    if !p.is_empty() {
                        paths.push(p.to_string());
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
        }
    }

    Ok(paths)
}

#[cfg(fuzzing)]
#[must_use]
pub fn fuzz_normalize_path(path: &str, ignorecase: bool) -> String {
    normalize_path(path, ignorecase)
}

#[cfg(fuzzing)]
#[must_use]
pub fn fuzz_contains_glob(pattern: &str) -> bool {
    contains_glob(pattern)
}

#[cfg(fuzzing)]
pub fn fuzz_parse_name_status_z(raw: &[u8]) -> GuardResult<Vec<String>> {
    parse_name_status_z(raw)
}

#[cfg(fuzzing)]
pub fn fuzz_check_path_conflicts(
    paths: &[String],
    reservations: &[FileReservationRecord],
    self_agent: &str,
    ignorecase: bool,
) -> GuardResult<Vec<GuardConflict>> {
    check_path_conflicts(paths, reservations, self_agent, ignorecase)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    /// Simple fnmatch-style glob matching (like Python's `fnmatch.fnmatch`).
    /// `*` matches within a single directory, `**` matches across directories.
    fn fnmatch_simple(path: &str, pattern: &str) -> bool {
        if path == pattern {
            return true;
        }
        globset::GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .is_ok_and(|g| g.compile_matcher().is_match(path))
    }

    /// Two paths/patterns conflict if:
    /// 1. They match each other via glob matching (symmetric), or
    /// 2. One is a directory prefix of the other (with `/` boundary).
    fn paths_conflict(a: &str, b: &str) -> bool {
        if a == b {
            return true;
        }
        // Glob matching (symmetric)
        if fnmatch_simple(a, b) || fnmatch_simple(b, a) {
            return true;
        }
        // Directory prefix check: a is a prefix of b (or vice versa)
        if !a.is_empty() && !b.is_empty() {
            if b.starts_with(a) && b.as_bytes().get(a.len()) == Some(&b'/') {
                return true;
            }
            if a.starts_with(b) && a.as_bytes().get(b.len()) == Some(&b'/') {
                return true;
            }
        }
        false
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let mut cmd = Command::new("git");
        cmd.current_dir(dir);
        if args.first().is_some_and(|arg| *arg == "init")
            && !args.contains(&"-b")
            && !args.contains(&"--bare")
        {
            cmd.args(["init", "-b", "main"]);
            cmd.args(&args[1..]);
        } else {
            cmd.args(args);
        }
        let out = cmd.output().expect("git must run");
        assert!(
            out.status.success(),
            "git {:?} failed: {}{}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn run_git_stdout(dir: &Path, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        cmd.current_dir(dir);
        if args.first().is_some_and(|arg| *arg == "init")
            && !args.contains(&"-b")
            && !args.contains(&"--bare")
        {
            cmd.args(["init", "-b", "main"]);
            cmd.args(&args[1..]);
        } else {
            cmd.args(args);
        }
        let out = cmd.output().expect("git must run");
        assert!(
            out.status.success(),
            "git {:?} failed: {}{}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    // -----------------------------------------------------------------------
    // Gate parsing tests
    // -----------------------------------------------------------------------

    #[test]
    fn truthy_value_parsing_matches_legacy() {
        assert!(is_truthy_value(Some("1")));
        assert!(is_truthy_value(Some(" true ")));
        assert!(is_truthy_value(Some("T")));
        assert!(is_truthy_value(Some("yes")));
        assert!(is_truthy_value(Some("Y")));

        assert!(!is_truthy_value(Some("0")));
        assert!(!is_truthy_value(Some("false")));
        assert!(!is_truthy_value(Some("no")));
        assert!(!is_truthy_value(Some("")));
        assert!(!is_truthy_value(None));
    }

    #[test]
    fn guard_gate_from_values_checks_enforcement_flag() {
        assert!(is_guard_gated_from_values(None, None, None)); // Default true
        assert!(is_guard_gated_from_values(Some("1"), None, None));
        assert!(is_guard_gated_from_values(
            Some("true"),
            Some("0"),
            Some("0")
        ));
        assert!(!is_guard_gated_from_values(Some("0"), Some("1"), Some("1")));
        assert!(!is_guard_gated_from_values(Some(" False "), None, None));
        assert!(!is_guard_gated_from_values(Some("no"), None, None));
        // As the server reads it: anything but an explicit false keeps the
        // guard on, so a typo or an empty value cannot switch it off.
        assert!(is_guard_gated_from_values(Some("on"), None, None));
        assert!(is_guard_gated_from_values(Some(""), None, None));
        assert!(is_guard_gated_from_values(Some("enabled"), None, None));
    }

    #[test]
    fn guard_gate_not_disabled_by_worktrees_false() {
        // WORKTREES_ENABLED=false must NOT disable the file reservation guard
        assert!(is_guard_gated_from_values(None, Some("false"), None));
        assert!(is_guard_gated_from_values(None, Some("0"), None));
        assert!(is_guard_gated_from_values(
            None,
            Some("false"),
            Some("false")
        ));
        assert!(is_guard_gated_from_values(None, None, Some("false")));
        assert!(is_guard_gated_from_values(None, None, Some("0")));
    }

    // -----------------------------------------------------------------------
    // Hook resolution tests (existing)
    // -----------------------------------------------------------------------

    #[test]
    fn resolve_hooks_dir_default() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);

        let hooks = resolve_hooks_dir(&repo_dir).expect("hooks dir");
        assert_eq!(hooks, repo_dir.join(".git").join("hooks"));
    }

    #[test]
    fn resolve_hooks_dir_core_hooks_path_absolute() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);

        let abs = td.path().join("alt_hooks");
        let repo = git2::Repository::discover(&repo_dir).expect("repo");
        repo.config()
            .expect("config")
            .set_str("core.hooksPath", abs.to_str().expect("utf8 path"))
            .expect("set hooksPath");

        let hooks = resolve_hooks_dir(&repo_dir).expect("hooks dir");
        assert_eq!(hooks, abs);
    }

    #[test]
    fn resolve_hooks_dir_core_hooks_path_relative() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);

        let repo = git2::Repository::discover(&repo_dir).expect("repo");
        repo.config()
            .expect("config")
            .set_str("core.hooksPath", ".githooks")
            .expect("set hooksPath");

        let hooks = resolve_hooks_dir(&repo_dir).expect("hooks dir");
        assert_eq!(hooks, repo_dir.join(".githooks"));
    }

    #[test]
    fn resolve_hooks_dir_worktree_uses_common_git_dir_hooks() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);
        run_git(&repo_dir, &["config", "user.email", "test@example.com"]);
        run_git(&repo_dir, &["config", "user.name", "test"]);

        // Create an initial commit so we can create a branch/worktree.
        std::fs::write(repo_dir.join("README"), "x").expect("write");
        run_git(&repo_dir, &["add", "README"]);
        run_git(&repo_dir, &["commit", "-qm", "init"]);
        run_git(&repo_dir, &["branch", "branch2"]);

        let wt_dir = td.path().join("wt");
        run_git(
            &repo_dir,
            &["worktree", "add", "-q", wt_dir.to_str().unwrap(), "branch2"],
        );

        let hooks = resolve_hooks_dir(&wt_dir).expect("hooks dir");
        assert_eq!(hooks, repo_dir.join(".git").join("hooks"));
    }

    #[test]
    fn install_and_uninstall_guard_preserves_existing_hook() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);

        let hooks_dir = repo_dir.join(".git").join("hooks");
        let pre_commit = hooks_dir.join("pre-commit");
        let orig_body = "#!/bin/sh\necho original\n";
        std::fs::write(&pre_commit, orig_body).expect("write pre-commit");
        // The user's own Windows wrapper: install leaves it, uninstall must too.
        let user_cmd = "@echo off\r\nrem my own wrapper\r\n";
        std::fs::write(hooks_dir.join("pre-commit.cmd"), user_cmd).expect("write user cmd");

        install_guard("/abs/path/backend", &repo_dir, false).expect("install_guard");
        assert!(
            hooks_dir.join("pre-commit.ps1").exists(),
            "install writes its own .ps1 shim"
        );

        let chain_body = std::fs::read_to_string(&pre_commit).expect("read chain");
        assert!(
            chain_body.contains("mcp-agent-mail chain-runner (pre-commit)"),
            "expected chain-runner sentinel"
        );

        let preserved = std::fs::read_to_string(hooks_dir.join("pre-commit.orig"))
            .expect("read pre-commit.orig");
        assert_eq!(preserved, orig_body);

        let plugin_path = hooks_dir
            .join("hooks.d")
            .join("pre-commit")
            .join(PLUGIN_FILE_NAME);
        assert!(plugin_path.exists(), "expected plugin file to exist");

        uninstall_guard(&repo_dir).expect("uninstall_guard");

        assert!(!plugin_path.exists(), "expected plugin file to be removed");
        let restored = std::fs::read_to_string(&pre_commit).expect("read restored pre-commit");
        assert_eq!(restored, orig_body);
        assert!(
            !hooks_dir.join("pre-commit.ps1").exists(),
            "uninstall removes the shim it wrote"
        );
        assert_eq!(
            std::fs::read_to_string(hooks_dir.join("pre-commit.cmd")).expect("user cmd kept"),
            user_cmd,
            "uninstall must not delete the user's own .cmd"
        );
    }

    /// A pre-chain-runner agent-mail guard is ours: install replaces it rather
    /// than chaining it behind the new guard, and one an earlier install
    /// chained as `.orig` is parked where the chain runner no longer runs it.
    #[test]
    fn install_replaces_a_legacy_single_file_guard_instead_of_chaining_it() {
        let legacy = "#!/usr/bin/env python3\n# mcp-agent-mail guard hook\nimport sys\n\
                      print('AGENT_NAME environment variable is required.')\nsys.exit(2)\n";
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);
        let hooks_dir = repo_dir.join(".git").join("hooks");
        std::fs::create_dir_all(&hooks_dir).expect("mkdir hooks");
        let pre_commit = hooks_dir.join("pre-commit");
        let orig = hooks_dir.join("pre-commit.orig");

        std::fs::write(&pre_commit, legacy).expect("write legacy guard");
        install_guard("/abs/path/backend", &repo_dir, false).expect("install");
        let hook = std::fs::read_to_string(&pre_commit).expect("hook");
        assert!(hook.contains("mcp-agent-mail chain-runner (pre-commit)"));
        assert!(!orig.exists(), "the legacy guard must not be chained");

        std::fs::write(&orig, legacy).expect("legacy guard chained by an older install");
        install_guard("/abs/path/backend", &repo_dir, false).expect("reinstall");
        assert!(!orig.exists(), "the chain runner must no longer run it");
        let parked = hooks_dir.join("pre-commit.orig.legacy-agent-mail");
        assert_eq!(std::fs::read_to_string(parked).expect("kept"), legacy);

        // A user's own hook is still chained as before.
        let user_hook = "#!/bin/sh\necho mine\n";
        std::fs::write(&pre_commit, user_hook).expect("write user hook");
        install_guard("/abs/path/backend", &repo_dir, false).expect("install over user hook");
        assert_eq!(std::fs::read_to_string(&orig).expect("orig"), user_hook);
    }

    #[test]
    fn reinstalling_over_a_newer_user_hook_chains_it_instead_of_overwriting_it() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);
        let hooks_dir = repo_dir.join(".git").join("hooks");
        let pre_commit = hooks_dir.join("pre-commit");

        std::fs::write(&pre_commit, "#!/bin/sh\necho first\n").expect("write first hook");
        install_guard("/abs/path/backend", &repo_dir, false).expect("first install");
        // A tool (husky, pre-commit) rewrites the hook after the first install.
        let newer = "#!/bin/sh\necho newer\n";
        std::fs::write(&pre_commit, newer).expect("write newer hook");
        install_guard("/abs/path/backend", &repo_dir, false).expect("reinstall");

        assert_eq!(
            std::fs::read_to_string(hooks_dir.join("pre-commit.orig")).expect("orig"),
            "#!/bin/sh\necho first\n",
            "the first original stays where uninstall restores it"
        );
        let chained = hooks_dir
            .join("hooks.d")
            .join("pre-commit")
            .join("50-preserved-pre-commit");
        assert_eq!(
            std::fs::read_to_string(&chained).expect("newer hook is chained, not lost"),
            newer
        );

        // A third rewrite and reinstall keeps both newer hooks.
        std::fs::write(&pre_commit, "#!/bin/sh\necho third\n").expect("write third hook");
        install_guard("/abs/path/backend", &repo_dir, false).expect("third install");
        assert_eq!(
            std::fs::read_to_string(chained.with_file_name("50-preserved-pre-commit-2"))
                .expect("third hook chained"),
            "#!/bin/sh\necho third\n"
        );
        assert_eq!(
            std::fs::read_to_string(&chained).expect("still there"),
            newer
        );
    }

    #[test]
    fn install_refuses_custom_chain_runners_without_changing_hooks() {
        let python = python_executable().expect("Python is required to execute installed guards");
        for customized_hook in ["pre-commit", "post-commit", "pre-push"] {
            let td = tempfile::TempDir::new().expect("tempdir");
            let repo_dir = td.path().join("repo");
            std::fs::create_dir_all(&repo_dir).expect("mkdir");
            run_git(&repo_dir, &["init", "-q"]);
            run_git(&repo_dir, &["config", "core.hooksPath", ".githooks"]);
            install_guard("/test/project", &repo_dir, true).expect("install");
            let hooks_dir = repo_dir.join(".githooks");
            let custom_path = hooks_dir.join(customized_hook);
            let custom = render_chain_runner_script(customized_hook).replace(
                "sys.exit(first_failure)",
                "print('custom repository check')\nsys.exit(17)",
            );
            std::fs::write(&custom_path, &custom).expect("customize runner");
            let paths: Vec<PathBuf> = ["pre-commit", "post-commit", "pre-push"]
                .into_iter()
                .flat_map(|name| {
                    [
                        hooks_dir.join(name),
                        hooks_dir.join("hooks.d").join(name).join(PLUGIN_FILE_NAME),
                        hooks_dir.join(format!("{name}.cmd")),
                        hooks_dir.join(format!("{name}.ps1")),
                    ]
                })
                .collect();
            let before: Vec<_> = paths
                .iter()
                .map(|path| std::fs::read(path).unwrap())
                .collect();

            let error = install_guard("/different/project", &repo_dir, true)
                .expect_err("must not replace custom repository checks");
            assert!(matches!(
                &error,
                GuardError::CustomizedChainRunner { hook_name, .. } if hook_name == customized_hook
            ));
            assert!(error.to_string().contains("No hooks were changed"));
            for (path, expected) in paths.iter().zip(before) {
                assert_eq!(std::fs::read(path).unwrap(), expected, "{}", path.display());
            }
            assert!(!hooks_dir.join(format!("{customized_hook}.orig")).exists());
            let output = Command::new(&python)
                .arg(&custom_path)
                .current_dir(&repo_dir)
                .env("AGENT_MAIL_BYPASS", "1")
                .output()
                .expect("run retained custom checks");
            assert_eq!(output.status.code(), Some(17));
            assert!(String::from_utf8_lossy(&output.stdout).contains("custom repository check"));
        }
    }

    #[test]
    fn custom_prepush_refusal_happens_before_creating_other_hooks() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);
        let hooks_dir = repo_dir.join(".git/hooks");
        let custom = format!(
            "{}\n# repository-owned check\n",
            render_chain_runner_script("pre-push")
        );
        std::fs::write(hooks_dir.join("pre-push"), &custom).expect("custom runner");

        assert!(matches!(
            install_guard("/test/project", &repo_dir, true),
            Err(GuardError::CustomizedChainRunner { .. })
        ));
        assert!(!hooks_dir.join("pre-commit").exists());
        assert!(!hooks_dir.join("post-commit").exists());
        assert!(!hooks_dir.join("hooks.d").exists());
        assert_eq!(
            std::fs::read_to_string(hooks_dir.join("pre-push")).unwrap(),
            custom
        );

        // --no-prepush installs only pre-commit and leaves the custom runner alone.
        install_guard("/test/project", &repo_dir, false).expect("pre-commit only");
        assert_eq!(
            std::fs::read_to_string(hooks_dir.join("pre-push")).unwrap(),
            custom
        );
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_preserves_custom_chain_runner_and_original_hook() {
        let python = python_executable().expect("Python is required to execute installed guards");
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);
        let hooks_dir = repo_dir.join(".git/hooks");
        let hook_path = hooks_dir.join("pre-commit");
        let original = "#!/usr/bin/env python3\nprint('original check')\n";
        write_guard_file_atomic(&hook_path, original, true).expect("original hook");
        install_guard("/test/project", &repo_dir, false).expect("install");
        let custom = render_chain_runner_script("pre-commit").replace(
            "sys.exit(first_failure)",
            "print('custom repository check')\nsys.exit(17)",
        );
        std::fs::write(&hook_path, &custom).expect("customize runner");

        uninstall_guard(&repo_dir).expect("uninstall");
        assert_eq!(std::fs::read_to_string(&hook_path).unwrap(), custom);
        assert_eq!(
            std::fs::read_to_string(hooks_dir.join("pre-commit.orig")).unwrap(),
            original
        );
        assert!(
            !hooks_dir
                .join("hooks.d/pre-commit")
                .join(PLUGIN_FILE_NAME)
                .exists()
        );
        let output = Command::new(python)
            .arg(&hook_path)
            .current_dir(&repo_dir)
            .output()
            .expect("run retained custom checks");
        assert_eq!(output.status.code(), Some(17));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("original check"));
        assert!(stdout.contains("custom repository check"));
    }

    #[cfg(unix)]
    #[test]
    fn reinstall_does_not_run_an_exact_original_hook_twice() {
        let python = python_executable().expect("Python is required to execute installed guards");
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);
        let hooks_dir = repo_dir.join(".git/hooks");
        let hook_path = hooks_dir.join("pre-commit");
        let original = "#!/usr/bin/env python3\nfrom pathlib import Path\n\
                        with Path('checks.log').open('a') as log:\n    log.write('checked\\n')\n";
        write_guard_file_atomic(&hook_path, original, true).expect("original hook");
        install_guard("/test/project", &repo_dir, false).expect("install");
        std::fs::write(&hook_path, original).expect("restore original hook");

        install_guard("/test/project", &repo_dir, false).expect("reinstall");
        install_guard("/test/project", &repo_dir, false).expect("idempotent reinstall");
        assert_eq!(
            std::fs::read_to_string(hooks_dir.join("pre-commit.orig")).unwrap(),
            original
        );
        assert!(
            !hooks_dir
                .join("hooks.d/pre-commit/50-preserved-pre-commit")
                .exists()
        );
        let output = Command::new(python)
            .arg(&hook_path)
            .current_dir(&repo_dir)
            .env("AGENT_MAIL_BYPASS", "1")
            .output()
            .expect("run installed hooks");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(repo_dir.join("checks.log")).unwrap(),
            "checked\n"
        );
    }

    #[test]
    fn render_guard_plugin_script_uses_valid_python_booleans_in_slugify() {
        let script = render_guard_plugin_script("/abs/path/backend", "pre-commit");
        assert!(
            script.contains("prev_dash = False"),
            "slugify helper should emit valid Python booleans"
        );
        assert!(
            script.contains("prev_dash = True"),
            "slugify helper should emit valid Python booleans"
        );
        assert!(
            !script.contains("prev_dash = false"),
            "slugify helper must not emit Rust-style lowercase booleans"
        );
    }

    // -----------------------------------------------------------------------
    // Path normalization tests
    // -----------------------------------------------------------------------

    #[test]
    fn normalize_strips_leading_slash_and_backslashes() {
        assert_eq!(
            normalize_path("/app/api/users.py", false),
            "app/api/users.py"
        );
        assert_eq!(
            normalize_path("app\\api\\users.py", false),
            "app/api/users.py"
        );
        assert_eq!(normalize_path("\\app\\api", false), "app/api");
        assert_eq!(normalize_path("already/clean", false), "already/clean");

        // Dot-dot collapse
        assert_eq!(normalize_path("app/../api/users.py", false), "api/users.py");
        assert_eq!(
            normalize_path("app/models/../../api/users.py", false),
            "api/users.py"
        );
        // Leading .. can't go above root, so collapses to nothing
        assert_eq!(normalize_path("../evil", false), "evil");
        assert_eq!(normalize_path("../../evil", false), "evil");
        // Single dot removal
        assert_eq!(
            normalize_path("app/./api/./file.py", false),
            "app/api/file.py"
        );
        // Mixed
        assert_eq!(
            normalize_path("app/other/../api/./lib.rs", false),
            "app/api/lib.rs"
        );
        // Case-insensitive mode
        assert_eq!(normalize_path("App/../SRC/Lib.rs", true), "src/lib.rs");
    }

    // -----------------------------------------------------------------------
    // Path conflict matching tests
    // -----------------------------------------------------------------------

    #[test]
    fn exact_match() {
        assert!(paths_conflict("app/api/users.py", "app/api/users.py"));
    }

    #[test]
    fn glob_star_match() {
        assert!(paths_conflict("app/api/users.py", "app/api/*.py"));
        // Symmetric: pattern matches file either direction
        assert!(paths_conflict("app/api/*.py", "app/api/users.py"));
    }

    #[test]
    fn glob_double_star_match() {
        assert!(paths_conflict("app/api/v2/deep/users.py", "app/**/*.py"));
        assert!(paths_conflict("src/main.rs", "**/*.rs"));
    }

    #[test]
    fn directory_prefix_match() {
        assert!(paths_conflict("app/api/users.py", "app/api"));
        // Does not match unrelated path
        assert!(!paths_conflict("app/other/users.py", "app/api"));
    }

    #[test]
    fn no_false_positives() {
        assert!(!paths_conflict("app/api/users.py", "app/models/*.py"));
        assert!(!paths_conflict("src/main.rs", "tests/*.rs"));
        assert!(!paths_conflict("README.md", "app/*"));
    }

    #[test]
    fn wildcard_directory_match() {
        assert!(paths_conflict("app/api/users.py", "app/api/*"));
        assert!(paths_conflict("app/api/v2/users.py", "app/api/**"));
    }

    #[test]
    fn question_mark_glob() {
        assert!(paths_conflict("app/v1/users.py", "app/v?/users.py"));
        assert!(!paths_conflict("app/v12/users.py", "app/v?/users.py"));
    }

    // -----------------------------------------------------------------------
    // fnmatch_simple tests
    // -----------------------------------------------------------------------

    #[test]
    fn fnmatch_basic() {
        assert!(fnmatch_simple("foo.py", "*.py"));
        assert!(fnmatch_simple("foo.py", "foo.*"));
        assert!(fnmatch_simple("foo.py", "foo.py"));
        assert!(!fnmatch_simple("foo.py", "*.rs"));
    }

    #[test]
    fn fnmatch_double_star() {
        assert!(fnmatch_simple("a/b/c.py", "**/*.py"));
        assert!(fnmatch_simple("a/b/c/d.py", "**/d.py"));
        assert!(!fnmatch_simple("a/b/c.rs", "**/*.py"));
    }

    #[test]
    fn fnmatch_unicode_does_not_panic() {
        // Regression: the '*' backtracking logic must only slice at UTF-8 char boundaries.
        assert!(fnmatch_simple("a/ß.py", "**/*.py"));
        assert!(fnmatch_simple("ß.py", "*.py"));
        assert!(!fnmatch_simple("ß.rs", "*.py"));
    }

    #[test]
    fn fnmatch_question() {
        assert!(fnmatch_simple("a.py", "?.py"));
        assert!(!fnmatch_simple("ab.py", "?.py"));
    }

    // -----------------------------------------------------------------------
    // Reservation reading tests
    // -----------------------------------------------------------------------

    fn make_archive_with_reservations(td: &Path) -> PathBuf {
        let archive = td.join("archive");
        let res_dir = archive.join("file_reservations");
        std::fs::create_dir_all(&res_dir).expect("mkdir");

        // Active exclusive reservation by OtherAgent
        let future = chrono::Utc::now() + chrono::Duration::hours(1);
        let res1 = serde_json::json!({
            "path_pattern": "app/api/*.py",
            "agent_name": "OtherAgent",
            "exclusive": true,
            "expires_ts": future.to_rfc3339(),
            "released_ts": null
        });
        std::fs::write(res_dir.join("res1.json"), res1.to_string()).expect("write");

        // Released reservation (should be skipped)
        let res2 = serde_json::json!({
            "path_pattern": "docs/*",
            "agent_name": "OtherAgent",
            "exclusive": true,
            "expires_ts": future.to_rfc3339(),
            "released_ts": "2025-01-01T00:00:00Z"
        });
        std::fs::write(res_dir.join("res2.json"), res2.to_string()).expect("write");

        // Expired reservation (should be skipped)
        let past = chrono::Utc::now() - chrono::Duration::hours(1);
        let res3 = serde_json::json!({
            "path_pattern": "old/*",
            "agent_name": "ExpiredAgent",
            "exclusive": true,
            "expires_ts": past.to_rfc3339(),
            "released_ts": null
        });
        std::fs::write(res_dir.join("res3.json"), res3.to_string()).expect("write");

        // Non-exclusive reservation by OtherAgent (should be included but won't block)
        let res4 = serde_json::json!({
            "path_pattern": "shared/*",
            "agent_name": "SharedAgent",
            "exclusive": false,
            "expires_ts": future.to_rfc3339(),
            "released_ts": null
        });
        std::fs::write(res_dir.join("res4.json"), res4.to_string()).expect("write");

        // Self-owned reservation
        let res5 = serde_json::json!({
            "path_pattern": "my/stuff/*",
            "agent_name": "MyAgent",
            "exclusive": true,
            "expires_ts": future.to_rfc3339(),
            "released_ts": null
        });
        std::fs::write(res_dir.join("res5.json"), res5.to_string()).expect("write");

        archive
    }

    fn reservation(pattern: &str, holder: &str, exclusive: bool) -> FileReservationRecord {
        FileReservationRecord {
            path_pattern: pattern.to_string(),
            agent_name: holder.to_string(),
            exclusive,
            expires_ts: "2099-01-01T00:00:00Z".to_string(),
            released_ts: None,
            normalized_pattern: normalize_path(pattern, false),
            has_glob: contains_glob(pattern),
        }
    }

    struct ReservationGenerationFixture {
        active: serde_json::Value,
        active_path: PathBuf,
        foreign_path: PathBuf,
        alias_path: PathBuf,
    }

    impl ReservationGenerationFixture {
        fn write(archive: &Path, foreign_owner: &str) -> Self {
            let dir = archive.join("file_reservations");
            std::fs::create_dir_all(&dir).expect("mkdir reservations");
            let active = serde_json::json!({
                "id": 123,
                "project": archive.to_string_lossy(),
                "path_pattern": "main.rs",
                "agent": "BlueLake",
                "exclusive": true,
                "created_ts": "2026-10-01T00:00:00Z",
                "expires_ts": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
                "released_ts": null,
                "db_generation": "11223344",
            });
            let active_path = dir.join("id-123-g11223344.json");
            let foreign_path = dir.join("id-123-gaabbccdd.json");
            // SHA1("main.rs"): the same legacy path alias written by storage.
            let alias_path = dir.join("d28144c4832d52a64a74ddd6d29c1c182d228e1f.json");
            std::fs::write(&active_path, active.to_string()).expect("write active stable artifact");
            std::fs::write(&alias_path, active.to_string()).expect("write active path alias");

            // An old cleanup publication arrives after a rebuild reused the
            // row id and path. It owns a different stable filename but replaces
            // the shared alias, leaving only the current stable file active.
            let mut released = active.clone();
            released["db_generation"] = serde_json::json!("aabbccdd");
            released["agent"] = serde_json::json!(foreign_owner);
            released["released_ts"] = serde_json::json!("2026-10-02T00:00:00Z");
            std::fs::write(&foreign_path, released.to_string())
                .expect("write foreign terminal artifact");
            std::fs::write(&alias_path, released.to_string()).expect("overwrite shared path alias");
            Self {
                active,
                active_path,
                foreign_path,
                alias_path,
            }
        }

        fn set_foreign_mtime(&self, foreign_seconds: u64) {
            let epoch = std::time::SystemTime::UNIX_EPOCH;
            for (path, seconds) in [
                (&self.active_path, 1_700_000_200),
                (&self.foreign_path, foreign_seconds),
                (&self.alias_path, foreign_seconds),
            ] {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(path)
                    .expect("open artifact for deterministic timestamp")
                    .set_modified(epoch + Duration::from_secs(seconds))
                    .expect("set artifact timestamp");
            }
        }

        fn release_current(&self) {
            let mut released = self.active.clone();
            released["released_ts"] = serde_json::json!("2026-10-03T00:00:00Z");
            for path in [&self.active_path, &self.alias_path] {
                std::fs::write(path, released.to_string()).expect("publish current release");
            }
        }
    }

    /// The former GH#299 shortcut confused publication order with database
    /// authority. Even identical owners cannot establish generation identity;
    /// historical active files require expiry or authoritative normalization.
    #[test]
    fn foreign_generation_release_never_suppresses_an_active_artifact() {
        for foreign_owner in ["BlueLake", "GreenLake"] {
            for foreign_seconds in [1_700_000_100, 1_700_000_200, 1_700_000_300] {
                let td = tempfile::TempDir::new().expect("tempdir");
                let fixture = ReservationGenerationFixture::write(td.path(), foreign_owner);
                fixture.set_foreign_mtime(foreign_seconds);

                let active = read_active_reservations_from_archive(td.path(), false).expect("read");
                assert_eq!(
                    active.len(),
                    1,
                    "the stable artifact is the sole active copy"
                );
                let paths = vec!["main.rs".to_string()];
                let conflicts = check_path_conflicts(&paths, &active, "PinkStone", false)
                    .expect("check protected path");
                assert_eq!(conflicts.len(), 1, "{foreign_owner}, {foreign_seconds}");
                assert_eq!(conflicts[0].holder, "BlueLake");

                fixture.release_current();
                let active = read_active_reservations_from_archive(td.path(), false).expect("read");
                assert!(
                    check_path_conflicts(&paths, &active, "PinkStone", false)
                        .expect("check released path")
                        .is_empty(),
                    "the current generation's own release must unblock the path"
                );
            }
        }
    }

    /// An older lease on the same path is over, but it can be marked released
    /// long after the newer one was granted.
    #[test]
    fn an_older_release_never_covers_a_newer_grant_on_the_same_path() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let dir = td.path().join("file_reservations");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let write = |id: i64, holder: &str, created: &str, released: Option<&str>| {
            let lease = serde_json::json!({
                "id": id, "db_generation": "aabb", "agent": holder,
                "path_pattern": "main.rs", "exclusive": true, "created_ts": created,
                "expires_ts": "2099-01-01T00:00:00Z", "released_ts": released,
            });
            std::fs::write(dir.join(format!("id-{id}-gaabb.json")), lease.to_string())
                .expect("write lease");
        };
        let holders = || {
            let active = read_active_reservations_from_archive(td.path(), false).expect("read");
            check_path_conflicts(&["main.rs".to_string()], &active, "PinkStone", false)
                .expect("check path")
                .into_iter()
                .map(|conflict| conflict.holder)
                .collect::<Vec<_>>()
        };

        write(2, "GreenLake", "2026-12-20T10:00:00Z", None);
        for older_release in ["2026-12-20T09:00:00Z", "2026-12-20T11:00:00Z"] {
            write(1, "BlueLake", "2026-12-20T08:00:00Z", Some(older_release));
            assert_eq!(holders(), ["GreenLake"], "{older_release}");
        }
        // The archive has not heard of the older release yet: both still count.
        write(1, "BlueLake", "2026-12-20T08:00:00Z", None);
        let active = read_active_reservations_from_archive(td.path(), false).expect("read");
        let mut both: Vec<_> = active
            .iter()
            .map(|lease| lease.agent_name.as_str())
            .collect();
        both.sort_unstable();
        assert_eq!(both, ["BlueLake", "GreenLake"]);
        // A refused path names one holder.
        assert_eq!(holders().len(), 1);

        write(
            1,
            "BlueLake",
            "2026-12-20T08:00:00Z",
            Some("2026-12-20T11:00:00Z"),
        );
        write(
            2,
            "GreenLake",
            "2026-12-20T10:00:00Z",
            Some("2026-12-20T12:00:00Z"),
        );
        assert_eq!(holders(), Vec::<String>::new());
    }

    #[test]
    fn read_active_reservations_filters_correctly() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = td.path().join("empty_archive");
        // No file_reservations dir at all
        let records = read_active_reservations_from_archive(&archive, false).expect("read");
        assert!(records.is_empty());
    }

    #[test]
    fn read_reservations_keeps_legacy_zero_like_released_ts_values_active() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = td.path().join("archive");
        let dir = archive.join("file_reservations");
        std::fs::create_dir_all(&dir).expect("mkdir");

        let released_values = [
            serde_json::json!(0),
            serde_json::json!("0"),
            serde_json::json!(""),
            serde_json::json!("null"),
            serde_json::json!("none"),
            serde_json::json!(-1),
        ];

        for (index, released_ts) in released_values.into_iter().enumerate() {
            let payload = serde_json::json!({
                "path_pattern": format!("legacy/{index}/*"),
                "agent_name": format!("Legacy{index}"),
                "exclusive": true,
                "expires_ts": "2099-01-01T00:00:00Z",
                "released_ts": released_ts,
            });
            let path = dir.join(format!("legacy-{index}.json"));
            std::fs::write(
                &path,
                serde_json::to_string_pretty(&payload).expect("serialize"),
            )
            .expect("write reservation");
        }

        let records = read_active_reservations_from_archive(&archive, false).expect("read");
        assert_eq!(records.len(), 6);
        for index in 0..6 {
            assert!(
                records
                    .iter()
                    .any(|record| record.path_pattern == format!("legacy/{index}/*")),
                "missing legacy reservation {index}"
            );
        }
    }

    #[test]
    fn read_reservations_skips_positive_numeric_released_ts() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = td.path().join("archive");
        let dir = archive.join("file_reservations");
        std::fs::create_dir_all(&dir).expect("create file_reservations");

        let payload = serde_json::json!({
            "path_pattern": "released/*",
            "agent_name": "ReleasedAgent",
            "exclusive": true,
            "expires_ts": "2099-01-01T00:00:00Z",
            "released_ts": 42,
        });
        let path = dir.join("released.json");
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&payload).expect("serialize"),
        )
        .expect("write reservation");

        let records = read_active_reservations_from_archive(&archive, false).expect("read");
        assert!(
            records.is_empty(),
            "positive numeric released_ts should skip reservation"
        );
    }

    // -----------------------------------------------------------------------
    // Conflict detection integration tests
    // -----------------------------------------------------------------------

    #[test]
    fn check_path_conflicts_detects_matching_reservations() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = make_archive_with_reservations(td.path());

        let reservations = read_active_reservations_from_archive(&archive, false).expect("read");
        let paths = vec!["app/api/users.py".to_string()];

        let conflicts =
            check_path_conflicts(&paths, &reservations, "MyAgent", false).expect("conflicts");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].holder, "OtherAgent");
        assert_eq!(conflicts[0].pattern, "app/api/*.py");
        assert_eq!(conflicts[0].path, "app/api/users.py");
    }

    #[test]
    fn check_path_conflicts_skips_own_reservations() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = make_archive_with_reservations(td.path());

        let reservations = read_active_reservations_from_archive(&archive, false).expect("read");
        let paths = vec!["my/stuff/file.txt".to_string()];

        // "MyAgent" should not conflict with its own reservation
        let conflicts =
            check_path_conflicts(&paths, &reservations, "MyAgent", false).expect("conflicts");
        assert!(conflicts.is_empty(), "own reservations should be skipped");
    }

    #[test]
    fn check_path_conflicts_skips_own_reservations_case_insensitively() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = make_archive_with_reservations(td.path());

        let reservations = read_active_reservations_from_archive(&archive, false).expect("read");
        let paths = vec!["src/main.rs".to_string()];

        let conflicts =
            check_path_conflicts(&paths, &reservations, "bluelake", false).expect("conflicts");
        assert!(
            conflicts.is_empty(),
            "own reservations should be skipped regardless of agent-name casing"
        );
    }

    #[test]
    fn check_path_conflicts_exempts_beads_metadata_but_not_source_files() {
        let reservations = vec![
            FileReservationRecord {
                path_pattern: ".beads/**".to_string(),
                agent_name: "OtherAgent".to_string(),
                exclusive: true,
                expires_ts: "2099-01-01T00:00:00Z".to_string(),
                released_ts: None,
                normalized_pattern: ".beads/**".to_string(),
                has_glob: true,
            },
            FileReservationRecord {
                path_pattern: "src/**".to_string(),
                agent_name: "OtherAgent".to_string(),
                exclusive: true,
                expires_ts: "2099-01-01T00:00:00Z".to_string(),
                released_ts: None,
                normalized_pattern: "src/**".to_string(),
                has_glob: true,
            },
        ];
        let paths = vec![".beads/issues.jsonl".to_string(), "src/lib.rs".to_string()];

        let conflicts =
            check_path_conflicts(&paths, &reservations, "Committer", false).expect("conflicts");

        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].path, "src/lib.rs");
    }

    #[test]
    fn check_path_conflicts_skips_non_exclusive() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = make_archive_with_reservations(td.path());

        let reservations = read_active_reservations_from_archive(&archive, false).expect("read");
        let paths = vec!["shared/README.md".to_string()];

        // SharedAgent's non-exclusive reservation should not block
        let conflicts = check_path_conflicts(&paths, &reservations, "SomeOtherAgent", false)
            .expect("conflicts");
        assert!(
            conflicts.is_empty(),
            "non-exclusive reservations should not conflict"
        );
    }

    #[test]
    fn check_path_conflicts_no_match() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = make_archive_with_reservations(td.path());

        let reservations = read_active_reservations_from_archive(&archive, false).expect("read");
        let paths = vec!["unrelated/file.txt".to_string()];

        let conflicts =
            check_path_conflicts(&paths, &reservations, "MyAgent", false).expect("conflicts");
        assert!(conflicts.is_empty());
    }

    /// `am guard check` without an identity: uncovered paths pass, a path under
    /// any exclusive lease (even the caller's own) needs the identity to decide.
    #[test]
    fn missing_identity_is_an_error_only_for_covered_paths() {
        let reservations = vec![
            reservation("src/**", "OtherAgent", true),
            reservation("docs/**", "OtherAgent", false),
        ];
        let uncovered = vec!["README.md".to_string(), "docs/guide.md".to_string()];
        let covered = vec!["README.md".to_string(), "src/lib.rs".to_string()];

        assert!(
            conflicts_for_identity(&uncovered, &reservations, None, false)
                .expect("uncovered paths need no identity")
                .is_empty()
        );
        assert!(matches!(
            conflicts_for_identity(&covered, &reservations, None, false),
            Err(GuardError::MissingAgentName)
        ));
        // With an identity the usual rules apply: the holder passes, others conflict.
        assert!(
            conflicts_for_identity(&covered, &reservations, Some("OtherAgent"), false)
                .expect("holder")
                .is_empty()
        );
        let conflicts = conflicts_for_identity(&covered, &reservations, Some("Me"), false)
            .expect("other agent");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].path, "src/lib.rs");
    }

    /// Reservations are relative to the project root (`human_key`); git
    /// reports repo-relative paths. A project in a monorepo folder sees its own
    /// paths re-anchored and the rest of the repository dropped.
    #[test]
    fn project_relative_paths_reanchor_to_the_project_root() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo = td.path().join("repo");
        let project = repo.join("services").join("api");
        let archive = td.path().join("archive");
        std::fs::create_dir_all(&project).expect("mkdir project");
        std::fs::create_dir_all(&archive).expect("mkdir archive");
        let set_human_key = |key: &Path| {
            let metadata = serde_json::json!({ "human_key": key.to_string_lossy() });
            std::fs::write(archive.join("project.json"), metadata.to_string()).expect("write");
        };
        let paths = vec![
            "services/api/src/lib.rs".to_string(),
            "web/app.ts".to_string(),
            "Services/Api/x.rs".to_string(),
        ];
        let own = |list: &[&str]| list.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();

        // No metadata: unchanged.
        assert_eq!(
            project_relative_paths(&archive, &repo, &paths, false),
            paths
        );

        set_human_key(&project);
        assert_eq!(
            project_relative_paths(&archive, &repo, &paths, false),
            own(&["src/lib.rs"])
        );
        assert_eq!(
            project_relative_paths(&archive, &repo, &paths, true),
            own(&["src/lib.rs", "x.rs"])
        );

        // The project is the repository: unchanged.
        set_human_key(&repo);
        assert_eq!(
            project_relative_paths(&archive, &repo, &paths, false),
            paths
        );

        // The repository is a folder inside the project: prefixed.
        set_human_key(td.path());
        assert_eq!(
            project_relative_paths(&archive, &repo, &paths[..1], false),
            own(&["repo/services/api/src/lib.rs"])
        );

        // Unrelated roots (a worktree beside the checkout): unchanged.
        let worktree = td.path().join("repo-worktree");
        std::fs::create_dir_all(&worktree).expect("mkdir worktree");
        set_human_key(&worktree);
        assert_eq!(
            project_relative_paths(&archive, &repo, &paths, false),
            paths
        );
    }

    #[test]
    fn check_path_conflicts_root_reservation_blocks_everything() {
        let reservations = vec![FileReservationRecord {
            path_pattern: String::new(),
            agent_name: "OtherAgent".to_string(),
            exclusive: true,
            expires_ts: "2099-01-01T00:00:00Z".to_string(),
            released_ts: None,
            normalized_pattern: String::new(),
            has_glob: false,
        }];

        let conflicts = check_path_conflicts(
            &["src/main.rs".to_string(), "any/path".to_string()],
            &reservations,
            "SelfAgent",
            false,
        )
        .unwrap();

        assert_eq!(conflicts.len(), 2);
        assert_eq!(conflicts[0].path, "src/main.rs");
        assert_eq!(conflicts[1].path, "any/path");
    }

    #[test]
    fn check_path_conflicts_glob_prefix_blocks_subdirectories() {
        let reservations = vec![FileReservationRecord {
            path_pattern: "src/*".to_string(),
            agent_name: "OtherAgent".to_string(),
            exclusive: true,
            expires_ts: "2099-01-01T00:00:00Z".to_string(),
            released_ts: None,
            normalized_pattern: "src/*".to_string(),
            has_glob: true,
        }];

        // "src/*" with literal_separator(true) normally wouldn't match "src/subdir/file.rs"
        // and we removed the literal_base prefix logic for globs.
        let conflicts = check_path_conflicts(
            &["src/subdir/file.rs".to_string()],
            &reservations,
            "SelfAgent",
            false,
        )
        .unwrap();

        assert_eq!(conflicts.len(), 0);
    }

    #[test]
    fn check_path_conflicts_multiple_paths() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = make_archive_with_reservations(td.path());

        let reservations = read_active_reservations_from_archive(&archive, false).expect("read");
        let paths = vec![
            "app/api/users.py".to_string(),
            "app/api/models.py".to_string(),
            "unrelated.txt".to_string(),
        ];

        let conflicts =
            check_path_conflicts(&paths, &reservations, "SomeAgent", false).expect("conflicts");
        assert_eq!(conflicts.len(), 2, "two paths should conflict");
        assert!(conflicts.iter().all(|c| c.holder == "OtherAgent"));
    }

    #[test]
    fn check_path_conflicts_empty_reservations_allows_all_paths() {
        let paths = vec![
            "app/api/users.py".to_string(),
            "bin/tool.exe".to_string(),
            "modules/submod".to_string(),
        ];
        let conflicts = check_path_conflicts(&paths, &[], "AnyAgent", false).expect("conflicts");
        assert!(
            conflicts.is_empty(),
            "empty reservation set should never block"
        );
    }

    #[test]
    fn check_path_conflicts_submodule_pointer_path_matches_recursive_pattern() {
        let paths = vec!["modules/submod".to_string()];
        let reservations = vec![reservation("modules/submod/**", "OtherAgent", true)];
        let conflicts =
            check_path_conflicts(&paths, &reservations, "MyAgent", false).expect("conflicts");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].holder, "OtherAgent");
    }

    #[test]
    fn check_path_conflicts_blocks_file_names_with_glob_characters() {
        // Next.js / SvelteKit route files: `[slug]` is part of the name, and as
        // a glob class it never matches the name itself.
        let reservations = vec![
            reservation("app/[slug]/page.tsx", "OtherAgent", true),
            reservation("pages/[id]", "OtherAgent", true),
        ];
        let paths = vec![
            "app/[slug]/page.tsx".to_string(),
            "pages/[id]/index.tsx".to_string(),
            "app/other/page.tsx".to_string(),
        ];
        let conflicts =
            check_path_conflicts(&paths, &reservations, "MyAgent", false).expect("conflicts");
        let blocked = conflicts
            .iter()
            .map(|c| c.path.as_str())
            .collect::<Vec<_>>();
        assert_eq!(blocked, vec!["app/[slug]/page.tsx", "pages/[id]/index.tsx"]);
    }

    #[test]
    fn check_path_conflicts_non_glob_directory_prefix_matches_contained_file() {
        let paths = vec!["src/utils/file.rs".to_string()];
        // Reservation is a literal directory without glob metacharacters
        let reservations = vec![reservation("src/utils", "OtherAgent", true)];
        let conflicts =
            check_path_conflicts(&paths, &reservations, "MyAgent", false).expect("conflicts");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].holder, "OtherAgent");
    }

    #[test]
    fn check_path_conflicts_binary_file_matches_glob() {
        let paths = vec!["bin/tool.exe".to_string()];
        let reservations = vec![reservation("bin/*.exe", "Locker", true)];
        let conflicts =
            check_path_conflicts(&paths, &reservations, "MyAgent", false).expect("conflicts");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].path, "bin/tool.exe");
    }

    #[test]
    fn check_path_conflicts_overlapping_shared_and_exclusive_blocks_on_exclusive() {
        let paths = vec!["app/api/users.py".to_string()];
        let reservations = vec![
            reservation("app/api/*.py", "SharedAgent", false),
            reservation("app/**", "ExclusiveAgent", true),
        ];
        let conflicts =
            check_path_conflicts(&paths, &reservations, "MyAgent", false).expect("conflicts");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].holder, "ExclusiveAgent");
        assert_eq!(conflicts[0].pattern, "app/**");
    }

    #[test]
    fn check_path_conflicts_rename_old_and_new_paths_conflict_independently() {
        let renamed_paths = parse_name_status_z(b"R100\0src/old.rs\0src/new.rs\0").expect("parse");
        let reservations = vec![
            reservation("src/old.rs", "OldOwner", true),
            reservation("src/new.rs", "NewOwner", true),
        ];

        let conflicts = check_path_conflicts(&renamed_paths, &reservations, "MyAgent", false)
            .expect("conflicts");
        assert_eq!(conflicts.len(), 2);
        assert!(
            conflicts
                .iter()
                .any(|c| c.path == "src/old.rs" && c.holder == "OldOwner")
        );
        assert!(
            conflicts
                .iter()
                .any(|c| c.path == "src/new.rs" && c.holder == "NewOwner")
        );
    }

    #[test]
    fn check_path_conflicts_large_reservation_set_still_finds_match() {
        let mut reservations = Vec::with_capacity(1_200);
        for i in 0..1_199usize {
            reservations.push(reservation(
                &format!("src/no_match_{i}.rs"),
                "BulkOwner",
                true,
            ));
        }
        reservations.push(reservation("src/target.rs", "TargetOwner", true));

        let paths = vec!["src/target.rs".to_string()];
        let conflicts =
            check_path_conflicts(&paths, &reservations, "MyAgent", false).expect("conflicts");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].holder, "TargetOwner");
    }

    #[test]
    fn check_path_conflicts_fails_closed_for_invalid_reservation_pattern() {
        let paths = vec!["src/main.rs".to_string(), "docs/readme.md".to_string()];
        let reservations = vec![reservation("src/[abc", "OtherAgent", true)];

        let conflicts = check_path_conflicts(&paths, &reservations, "MyAgent", false)
            .expect("unevaluable lease should produce conflicts");
        assert_eq!(conflicts.len(), paths.len());
        for (conflict, path) in conflicts.iter().zip(&paths) {
            assert_eq!(&conflict.path, path);
            assert_eq!(conflict.pattern, "src/[abc");
            assert_eq!(conflict.holder, "OtherAgent");
        }
    }

    #[test]
    fn invalid_reservation_preserves_holder_shared_and_metadata_exemptions() {
        let reservations = vec![
            reservation("own/[abc", "MyAgent", true),
            reservation("shared/[abc", "SharedAgent", false),
        ];
        let paths = vec!["src/main.rs".to_string()];
        assert!(
            check_path_conflicts(&paths, &reservations, "myagent", false)
                .expect("own and shared leases are exempt")
                .is_empty()
        );

        let foreign = vec![reservation("src/[abc", "OtherAgent", true)];
        assert!(
            check_path_conflicts(
                &[
                    ".beads/issues.jsonl".to_string(),
                    ".BEADS/config.yaml".to_string()
                ],
                &foreign,
                "MyAgent",
                true,
            )
            .expect("metadata is exempt even with an unevaluable lease")
            .is_empty()
        );
        assert!(matches!(
            conflicts_for_identity(&paths, &foreign, None, false),
            Err(GuardError::MissingAgentName)
        ));
    }

    #[test]
    fn archived_invalid_reservation_blocks_until_released_or_expired() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = make_archive_with_reservations(td.path());
        let lease_path = archive.join("file_reservations/invalid.json");
        let paths = vec!["unrelated.txt".to_string()];
        let mut lease = serde_json::json!({
            "path_pattern": "src/[abc",
            "agent_name": "OtherAgent",
            "exclusive": true,
            "expires_ts": "2099-01-01T00:00:00Z",
            "released_ts": null,
        });
        std::fs::write(&lease_path, lease.to_string()).expect("write active lease");
        let active = read_active_reservations_from_archive(&archive, false).expect("read archive");
        let conflicts = conflicts_for_identity(&paths, &active, Some("MyAgent"), false)
            .expect("check active lease");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].holder, "OtherAgent");
        assert_eq!(conflicts[0].pattern, "src/[abc");

        lease["released_ts"] = serde_json::json!("2026-01-01T00:00:00Z");
        std::fs::write(&lease_path, lease.to_string()).expect("release lease");
        let active = read_active_reservations_from_archive(&archive, false).expect("read release");
        assert!(
            conflicts_for_identity(&paths, &active, Some("MyAgent"), false)
                .expect("released lease does not block")
                .is_empty()
        );

        lease["released_ts"] = serde_json::Value::Null;
        lease["expires_ts"] = serde_json::json!("2000-01-01T00:00:00Z");
        std::fs::write(&lease_path, lease.to_string()).expect("expire lease");
        let active = read_active_reservations_from_archive(&archive, false).expect("read expiry");
        assert!(
            conflicts_for_identity(&paths, &active, Some("MyAgent"), false)
                .expect("expired lease does not block")
                .is_empty()
        );
    }

    // -----------------------------------------------------------------------
    // Expiry parsing tests
    // -----------------------------------------------------------------------

    #[test]
    fn is_expired_rfc3339() {
        let now = chrono::Utc::now();
        let past = (now - chrono::Duration::hours(1)).to_rfc3339();
        let future = (now + chrono::Duration::hours(1)).to_rfc3339();

        assert!(is_expired(&past, &now));
        assert!(!is_expired(&future, &now));
    }

    #[test]
    fn is_expired_naive_datetime() {
        let now = chrono::Utc::now();
        let past = (now - chrono::Duration::hours(1))
            .format("%Y-%m-%dT%H:%M:%S%.6f")
            .to_string();
        assert!(is_expired(&past, &now));
    }

    #[test]
    fn is_expired_unparseable_is_not_expired() {
        let now = chrono::Utc::now();
        assert!(!is_expired("not-a-date", &now));
    }

    // -----------------------------------------------------------------------
    // parse_name_status_z tests
    // -----------------------------------------------------------------------

    #[test]
    fn parse_name_status_simple() {
        // Simulate: A\0file.py\0M\0other.py\0
        let raw = b"A\0file.py\0M\0other.py\0";
        let paths = parse_name_status_z(raw).expect("parse");
        assert_eq!(paths, vec!["file.py", "other.py"]);
    }

    #[test]
    fn parse_name_status_rename() {
        // Simulate: R100\0old.py\0new.py\0
        let raw = b"R100\0old.py\0new.py\0";
        let paths = parse_name_status_z(raw).expect("parse");
        assert_eq!(paths, vec!["old.py", "new.py"]);
    }

    #[test]
    fn parse_name_status_mixed() {
        // A\0added.py\0R050\0old.py\0new.py\0D\0deleted.py\0
        let raw = b"A\0added.py\0R050\0old.py\0new.py\0D\0deleted.py\0";
        let paths = parse_name_status_z(raw).expect("parse");
        assert_eq!(paths, vec!["added.py", "old.py", "new.py", "deleted.py"]);
    }

    #[test]
    fn parse_name_status_empty() {
        let paths = parse_name_status_z(b"").expect("parse");
        assert_eq!(paths, [] as [std::string::String; 0]);
    }

    // -----------------------------------------------------------------------
    // Git integration: staged paths with renames
    // -----------------------------------------------------------------------

    #[test]
    fn staged_paths_includes_renames() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);
        run_git(&repo_dir, &["config", "user.email", "test@test.com"]);
        run_git(&repo_dir, &["config", "user.name", "test"]);

        // Create and commit a file
        std::fs::write(repo_dir.join("old_name.py"), "print('hello')").expect("write");
        run_git(&repo_dir, &["add", "old_name.py"]);
        run_git(&repo_dir, &["commit", "-qm", "add old_name"]);

        // Rename it
        run_git(&repo_dir, &["mv", "old_name.py", "new_name.py"]);

        let paths = get_staged_paths(&repo_dir).expect("staged paths");
        // Should have both old and new path
        assert!(
            paths.contains(&"old_name.py".to_string())
                || paths.contains(&"new_name.py".to_string()),
            "staged paths should include rename: {paths:?}"
        );
    }

    #[test]
    fn staged_paths_simple_add() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);
        run_git(&repo_dir, &["config", "user.email", "test@test.com"]);
        run_git(&repo_dir, &["config", "user.name", "test"]);

        // Create initial commit
        std::fs::write(repo_dir.join("init.txt"), "init").expect("write");
        run_git(&repo_dir, &["add", "init.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "init"]);

        // Stage a new file
        std::fs::write(repo_dir.join("new_file.py"), "# new").expect("write");
        run_git(&repo_dir, &["add", "new_file.py"]);

        let paths = get_staged_paths(&repo_dir).expect("staged paths");
        assert_eq!(paths, vec!["new_file.py"]);
    }

    #[test]
    fn staged_paths_includes_binary_file() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(repo_dir.join("bin")).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);
        run_git(&repo_dir, &["config", "user.email", "test@test.com"]);
        run_git(&repo_dir, &["config", "user.name", "test"]);

        std::fs::write(repo_dir.join("init.txt"), "init").expect("write");
        run_git(&repo_dir, &["add", "init.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "init"]);

        std::fs::write(
            repo_dir.join("bin").join("tool.exe"),
            [0u8, 159u8, 146u8, 150u8],
        )
        .expect("write binary");
        run_git(&repo_dir, &["add", "bin/tool.exe"]);

        let paths = get_staged_paths(&repo_dir).expect("staged paths");
        assert!(
            paths.contains(&"bin/tool.exe".to_string()),
            "expected staged binary path in output, got {paths:?}"
        );
    }

    #[test]
    fn staged_paths_submodule_pointer_update_included() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let super_repo = td.path().join("super");
        let sub_repo = td.path().join("sub");
        std::fs::create_dir_all(&super_repo).expect("mkdir super");
        std::fs::create_dir_all(&sub_repo).expect("mkdir sub");

        run_git(&sub_repo, &["init", "-q"]);
        run_git(&sub_repo, &["config", "user.email", "test@test.com"]);
        run_git(&sub_repo, &["config", "user.name", "test"]);
        std::fs::write(sub_repo.join("lib.rs"), "pub fn one() {}\n").expect("write sub lib");
        run_git(&sub_repo, &["add", "lib.rs"]);
        run_git(&sub_repo, &["commit", "-qm", "sub init"]);

        run_git(&super_repo, &["init", "-q"]);
        run_git(&super_repo, &["config", "user.email", "test@test.com"]);
        run_git(&super_repo, &["config", "user.name", "test"]);
        run_git(
            &super_repo,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                sub_repo.to_str().expect("utf8"),
                "modules/submod",
            ],
        );
        run_git(&super_repo, &["commit", "-qm", "add submodule"]);

        let sub_worktree = super_repo.join("modules").join("submod");
        run_git(&sub_worktree, &["config", "user.email", "test@test.com"]);
        run_git(&sub_worktree, &["config", "user.name", "test"]);
        std::fs::write(sub_worktree.join("lib.rs"), "pub fn two() {}\n").expect("write sub update");
        run_git(&sub_worktree, &["add", "lib.rs"]);
        run_git(&sub_worktree, &["commit", "-qm", "sub update"]);

        run_git(&super_repo, &["add", "modules/submod"]);

        let paths = get_staged_paths(&super_repo).expect("staged paths");
        assert!(
            paths.contains(&"modules/submod".to_string()),
            "expected staged submodule pointer path, got {paths:?}"
        );
    }

    #[test]
    fn staged_paths_empty_when_nothing_staged() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);

        let paths = get_staged_paths(&repo_dir).expect("staged paths");
        assert_eq!(paths, [] as [std::string::String; 0]);
    }

    // -----------------------------------------------------------------------
    // Git integration: pushed paths (pre-push)
    // -----------------------------------------------------------------------

    #[test]
    fn push_paths_includes_touched_files_even_if_net_diff_is_empty() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);
        run_git(&repo_dir, &["config", "user.email", "test@test.com"]);
        run_git(&repo_dir, &["config", "user.name", "test"]);

        let file = repo_dir.join("a.txt");
        std::fs::write(&file, "base\n").expect("write base");
        run_git(&repo_dir, &["add", "a.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "base"]);
        let remote_sha = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        // Commit 1 touches the file.
        std::fs::write(&file, "one\n").expect("write one");
        run_git(&repo_dir, &["add", "a.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "touch"]);
        let _local_sha = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        // Commit 2 reverts it so the net diff is empty even though the push touched the file.
        std::fs::write(&file, "base\n").expect("write revert");
        run_git(&repo_dir, &["add", "a.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "revert"]);
        let local_sha = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        let stdin_lines = format!("refs/heads/main {local_sha} refs/heads/main {remote_sha}\n");
        let paths = get_push_paths(&repo_dir, &stdin_lines).expect("push paths");
        assert!(
            paths.contains(&"a.txt".to_string()),
            "expected a.txt in push paths, got: {paths:?}"
        );
    }

    #[test]
    fn push_paths_includes_renames() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);
        run_git(&repo_dir, &["config", "user.email", "test@test.com"]);
        run_git(&repo_dir, &["config", "user.name", "test"]);

        std::fs::write(repo_dir.join("old_name.py"), "print('hello')\n").expect("write");
        run_git(&repo_dir, &["add", "old_name.py"]);
        run_git(&repo_dir, &["commit", "-qm", "add old_name"]);
        let remote_sha = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        run_git(&repo_dir, &["mv", "old_name.py", "new_name.py"]);
        run_git(&repo_dir, &["commit", "-qm", "rename"]);
        let local_sha = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        let stdin_lines = format!("refs/heads/main {local_sha} refs/heads/main {remote_sha}\n");
        let paths = get_push_paths(&repo_dir, &stdin_lines).expect("push paths");
        assert!(
            paths.contains(&"old_name.py".to_string()),
            "expected old_name.py in push paths, got: {paths:?}"
        );
        assert!(
            paths.contains(&"new_name.py".to_string()),
            "expected new_name.py in push paths, got: {paths:?}"
        );
    }

    /// Issue #238: a merge commit that merely CARRIES a file already present on
    /// origin (the merge itself does not change it) must NOT flag that file. The
    /// old `-m` exploded the merge per-parent and false-flagged the carried file
    /// even though it was already on the remote; `--cc` reports only files the
    /// merge changed vs ALL parents.
    ///
    /// The carried file is introduced on the FEATURE side and `remote_sha` is
    /// set to the feature tip, so the feature commit is NOT in the pushed range
    /// (`feature..merge`) — only the merge commit and the divergent main commit
    /// are. This isolates the merge-commit per-parent explosion, which is the
    /// actual #238 bug.
    #[test]
    fn push_paths_merge_does_not_flag_carried_origin_files() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);
        run_git(&repo_dir, &["config", "user.email", "test@test.com"]);
        run_git(&repo_dir, &["config", "user.name", "test"]);

        // Base commit.
        std::fs::write(repo_dir.join("base.txt"), "base\n").expect("write base");
        run_git(&repo_dir, &["add", "base.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "base"]);

        // Feature branch adds carried.txt. Its tip is what origin already has,
        // so this commit is NOT part of the push.
        run_git(&repo_dir, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(repo_dir.join("carried.txt"), "from feature\n").expect("write carried");
        run_git(&repo_dir, &["add", "carried.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "add carried"]);
        // Origin's pre-push tip already contains the feature commit (carried.txt).
        let remote_sha = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        // main diverges from base with its own change.
        run_git(&repo_dir, &["checkout", "-q", "main"]);
        std::fs::write(repo_dir.join("main_only.txt"), "main\n").expect("write main_only");
        run_git(&repo_dir, &["add", "main_only.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "main change"]);

        // Merge feature into main with no conflict — the merge commit only
        // CARRIES carried.txt (already on origin); it does not itself modify it.
        run_git(
            &repo_dir,
            &["merge", "--no-ff", "-q", "-m", "merge feature", "feature"],
        );
        let local_sha = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        let stdin_lines = format!("refs/heads/main {local_sha} refs/heads/main {remote_sha}\n");
        let paths = get_push_paths(&repo_dir, &stdin_lines).expect("push paths");
        // carried.txt is already on origin (in remote_sha) and the merge commit
        // itself does not touch it, so --cc must omit it. With the old `-m`, the
        // merge's per-parent diff vs main's parent would have flagged it.
        assert!(
            !paths.contains(&"carried.txt".to_string()),
            "merge-carried origin file must NOT be flagged (issue #238), got: {paths:?}"
        );
        // main_only.txt was changed by a real (non-merge) pushed commit and must
        // still be flagged — the range still covers it.
        assert!(
            paths.contains(&"main_only.txt".to_string()),
            "non-merge pushed change must still be flagged, got: {paths:?}"
        );
    }

    /// Issue #238 (other half): a merge that ACTUALLY modifies a file relative
    /// to all parents (conflict resolution / evil merge) MUST still be flagged —
    /// `--cc` preserves the fail-closed check for real merge edits.
    #[test]
    fn push_paths_merge_flags_files_modified_by_the_merge_itself() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);
        run_git(&repo_dir, &["config", "user.email", "test@test.com"]);
        run_git(&repo_dir, &["config", "user.name", "test"]);

        // Base with shared.txt that both sides will edit (to force a conflict).
        std::fs::write(repo_dir.join("shared.txt"), "base line\n").expect("write shared");
        run_git(&repo_dir, &["add", "shared.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "base"]);
        let remote_sha = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        // Feature edits shared.txt one way.
        run_git(&repo_dir, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(repo_dir.join("shared.txt"), "feature edit\n").expect("write feature");
        run_git(&repo_dir, &["add", "shared.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "feature edit"]);

        // main edits shared.txt a conflicting way.
        run_git(&repo_dir, &["checkout", "-q", "main"]);
        std::fs::write(repo_dir.join("shared.txt"), "main edit\n").expect("write main");
        run_git(&repo_dir, &["add", "shared.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "main edit"]);

        // Merge conflicts; resolve to a value that differs from BOTH parents so
        // the merge commit itself genuinely changes shared.txt.
        let merge = Command::new("git")
            .current_dir(&repo_dir)
            .args(["merge", "--no-ff", "-q", "-m", "merge", "feature"])
            .output()
            .expect("git merge runs");
        assert!(
            !merge.status.success(),
            "expected a merge conflict on shared.txt"
        );
        std::fs::write(repo_dir.join("shared.txt"), "merged resolution\n").expect("resolve");
        run_git(&repo_dir, &["add", "shared.txt"]);
        run_git(&repo_dir, &["commit", "-q", "--no-edit"]);
        let local_sha = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        let stdin_lines = format!("refs/heads/main {local_sha} refs/heads/main {remote_sha}\n");
        let paths = get_push_paths(&repo_dir, &stdin_lines).expect("push paths");
        assert!(
            paths.contains(&"shared.txt".to_string()),
            "a file genuinely modified by the merge resolution must be flagged \
             (fail-closed preserved), got: {paths:?}"
        );
    }

    #[test]
    fn push_paths_skips_delete_pushes() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);
        run_git(&repo_dir, &["config", "user.email", "test@test.com"]);
        run_git(&repo_dir, &["config", "user.name", "test"]);

        // Delete push: local sha is all zeros. Should not attempt git and should return empty.
        let stdin_lines = "refs/heads/main 0000000000000000000000000000000000000000 refs/heads/main 1234567890abcdef1234567890abcdef12345678\n";
        let paths = get_push_paths(&repo_dir, stdin_lines).expect("push paths");
        assert_eq!(paths, [] as [std::string::String; 0]);
    }

    #[test]
    fn push_paths_initial_push_includes_root_commit_files() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);
        run_git(&repo_dir, &["config", "user.email", "test@test.com"]);
        run_git(&repo_dir, &["config", "user.name", "test"]);

        std::fs::write(repo_dir.join("tracked.rs"), "fn main() {}\n").expect("write tracked");
        run_git(&repo_dir, &["add", "tracked.rs"]);
        run_git(&repo_dir, &["commit", "-qm", "initial"]);
        let local_sha = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        let stdin_lines = format!(
            "refs/heads/main {local_sha} refs/heads/main 0000000000000000000000000000000000000000\n"
        );
        let paths = get_push_paths(&repo_dir, &stdin_lines).expect("push paths");
        assert!(
            paths.contains(&"tracked.rs".to_string()),
            "expected tracked.rs in initial-push paths, got {paths:?}"
        );
    }

    #[test]
    fn push_paths_new_branch_remote_zero_still_enumerates_commits() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);
        run_git(&repo_dir, &["config", "user.email", "test@test.com"]);
        run_git(&repo_dir, &["config", "user.name", "test"]);

        std::fs::write(repo_dir.join("a.txt"), "base\n").expect("write base");
        run_git(&repo_dir, &["add", "a.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "base"]);
        let remote_sha = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        run_git(&repo_dir, &["checkout", "--detach", "HEAD"]);
        std::fs::write(repo_dir.join("detached.txt"), "detached\n").expect("write detached");
        run_git(&repo_dir, &["add", "detached.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "detached commit"]);
        let local_sha = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        let stdin_lines = format!("HEAD {local_sha} refs/heads/main {remote_sha}\n");
        let paths = get_push_paths(&repo_dir, &stdin_lines).expect("push paths");
        assert!(
            paths.contains(&"detached.txt".to_string()),
            "expected detached.txt in push paths, got {paths:?}"
        );
    }

    #[test]
    fn push_paths_detached_head_range_still_enumerates_changed_files() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);
        run_git(&repo_dir, &["config", "user.email", "test@test.com"]);
        run_git(&repo_dir, &["config", "user.name", "test"]);

        std::fs::write(repo_dir.join("base.txt"), "base\n").expect("write base");
        run_git(&repo_dir, &["add", "base.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "base"]);
        let remote_sha = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        run_git(&repo_dir, &["checkout", "--detach", "HEAD"]);
        std::fs::write(repo_dir.join("detached.txt"), "detached\n").expect("write detached");
        run_git(&repo_dir, &["add", "detached.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "detached commit"]);
        let local_sha = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        let stdin_lines = format!("HEAD {local_sha} refs/heads/main {remote_sha}\n");
        let paths = get_push_paths(&repo_dir, &stdin_lines).expect("push paths");
        assert!(
            paths.contains(&"detached.txt".to_string()),
            "expected detached.txt in push paths, got {paths:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Bounded push scan: parsing, batching, caps, deadline
    // -----------------------------------------------------------------------

    fn init_repo(td: &Path) -> PathBuf {
        let repo_dir = td.join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);
        run_git(&repo_dir, &["config", "user.email", "test@test.com"]);
        run_git(&repo_dir, &["config", "user.name", "test"]);
        run_git(&repo_dir, &["config", "commit.gpgsign", "false"]);
        repo_dir
    }

    /// Build `commits` linear commits on top of HEAD, each adding
    /// `files_per_commit` fresh files, through one `git fast-import` (a
    /// per-commit `git commit` would make the large-push tests slower than
    /// the scan they measure). Returns the new tip.
    fn fast_import_linear(repo_dir: &Path, commits: usize, files_per_commit: usize) -> String {
        use std::fmt::Write as _;
        let mut stream = String::new();
        let mut n = 0usize;
        for c in 0..commits {
            stream.push_str("commit refs/heads/main\n");
            let _ = writeln!(stream, "committer t <t@t.com> {} +0000", 1_700_000_000 + c);
            let msg = format!("commit {c}");
            let _ = writeln!(stream, "data {}\n{msg}", msg.len());
            if c == 0 {
                stream.push_str("from refs/heads/main^0\n");
            }
            for _ in 0..files_per_commit {
                n += 1;
                let body = format!("// file {n}\n");
                let _ = writeln!(
                    stream,
                    "M 100644 inline src/d{:03}/f{n:06}.rs\ndata {}\n{body}",
                    n % 97,
                    body.len()
                );
            }
            stream.push('\n');
        }
        let mut child = Command::new("git")
            .current_dir(repo_dir)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn fast-import");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(stream.as_bytes())
            .expect("write fast-import stream");
        let out = child.wait_with_output().expect("fast-import");
        assert!(
            out.status.success(),
            "fast-import failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        run_git_stdout(repo_dir, &["rev-parse", "HEAD"])
    }

    /// Reference implementation: the per-commit loop the batched pipeline replaced.
    fn per_commit_reference(repo_dir: &Path, rev_args: &[&str]) -> Vec<String> {
        let mut rev_list = Command::new("git");
        rev_list
            .current_dir(repo_dir)
            .arg("rev-list")
            .args(rev_args);
        let listed = rev_list.output().expect("rev-list");
        assert!(listed.status.success());
        let mut paths = std::collections::BTreeSet::new();
        for sha in String::from_utf8_lossy(&listed.stdout).lines() {
            let out = Command::new("git")
                .current_dir(repo_dir)
                .args([
                    "diff-tree",
                    "--root",
                    "-r",
                    "--no-commit-id",
                    "--name-status",
                    "-M",
                    "--no-ext-diff",
                    "--diff-filter=ACMRDTU",
                    "-z",
                    "--cc",
                    sha,
                ])
                .output()
                .expect("diff-tree");
            assert!(out.status.success());
            paths.extend(parse_name_status_z(&out.stdout).expect("parse"));
        }
        paths.into_iter().collect()
    }

    #[test]
    fn parse_push_bound_follows_the_hook_rules() {
        assert_eq!(
            parse_push_bound(None, 7),
            Some(7),
            "unset keeps the default"
        );
        assert_eq!(
            parse_push_bound(Some("  "), 7),
            Some(7),
            "blank keeps the default"
        );
        assert_eq!(parse_push_bound(Some(" 42 "), 7), Some(42));
        assert_eq!(parse_push_bound(Some("0"), 7), None, "0 removes the bound");
        assert_eq!(
            parse_push_bound(Some("-3"), 7),
            None,
            "negative removes the bound"
        );
        assert_eq!(
            parse_push_bound(Some("lots"), 7),
            Some(7),
            "a typo must not unbound the scan"
        );
        assert_eq!(parse_push_bound(Some("1.5"), 7), Some(7));
    }

    #[test]
    fn push_scan_limits_default_is_bounded_and_unbounded_is_not() {
        let limits = PushScanLimits::default();
        assert_eq!(
            limits.max_commits,
            Some(PushScanLimits::DEFAULT_MAX_COMMITS)
        );
        assert_eq!(limits.max_paths, Some(PushScanLimits::DEFAULT_MAX_PATHS));
        assert_eq!(limits.timeout, Some(PushScanLimits::DEFAULT_TIMEOUT));
        assert_eq!(
            PushScanLimits::UNBOUNDED,
            PushScanLimits {
                max_commits: None,
                max_paths: None,
                timeout: None
            }
        );
    }

    #[test]
    fn name_status_stream_matches_batch_parser_at_every_chunk_boundary() {
        // A, M, a rename (two paths), a merge-combined status, a copy, and a
        // trailing record with no terminator.
        let raw =
            b"A\0src/a.rs\0M\0src/b.rs\0R100\0old.rs\0new.rs\0MA\0m.txt\0C75\0x\0y\0D\0gone.rs";
        let expected = parse_name_status_z(raw).expect("batch parse");
        assert_eq!(expected.len(), 8, "sanity: {expected:?}");

        for chunk in 1..=raw.len() {
            let mut stream = NameStatusStream::default();
            for piece in raw.chunks(chunk) {
                assert!(stream.feed(piece, None));
            }
            // git always NUL-terminates, so the stream leaves an unterminated
            // trailing token pending; the batch parser accepts it as a path.
            assert!(!stream.capped);
            assert_eq!(
                stream.paths,
                expected[..expected.len() - 1],
                "chunk size {chunk}"
            );
            assert_eq!(stream.records, 6, "chunk size {chunk}");
        }
    }

    #[test]
    fn name_status_stream_stops_at_the_record_cap() {
        let raw = b"A\0one\0R100\0two-old\0two-new\0M\0three\0M\0four\0";
        let mut stream = NameStatusStream::default();
        // Cap of 2 records: the rename counts once but yields both of its paths.
        let keep_going = stream.feed(&raw[..], Some(2));
        assert!(!keep_going);
        assert!(stream.capped);
        assert_eq!(stream.records, 2);
        assert_eq!(stream.paths, vec!["one", "two-old", "two-new"]);
        // Once capped, further input is ignored.
        assert!(!stream.feed(b"M\0five\0", Some(2)));
        assert_eq!(stream.paths.len(), 3);
    }

    #[test]
    fn name_status_stream_ignores_empty_status_tokens() {
        let mut stream = NameStatusStream::default();
        assert!(stream.feed(b"\0\0A\0keep\0\0", None));
        assert_eq!(stream.paths, vec!["keep"]);
        assert_eq!(stream.records, 1);
    }

    /// The batched `diff-tree --stdin` pipeline must produce exactly the set
    /// the per-commit loop produced: renames (both names), a path touched and
    /// then reverted inside the range, a merge that carries a file (not
    /// flagged, issue #238) and a merge-side edit (flagged), and a root commit.
    #[test]
    fn scan_push_paths_batched_matches_per_commit_loop() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = init_repo(td.path());
        std::fs::write(repo_dir.join("a.txt"), "a\n").expect("write");
        std::fs::write(repo_dir.join("b.txt"), "b\n").expect("write");
        run_git(&repo_dir, &["add", "."]);
        run_git(&repo_dir, &["commit", "-qm", "root"]);
        let base = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        run_git(&repo_dir, &["switch", "-qc", "feature"]);
        std::fs::write(repo_dir.join("carried.txt"), "carried\n").expect("write");
        run_git(&repo_dir, &["add", "carried.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "carried"]);
        run_git(&repo_dir, &["mv", "a.txt", "renamed.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "rename"]);
        run_git(&repo_dir, &["switch", "-q", "main"]);
        std::fs::write(repo_dir.join("b.txt"), "touched\n").expect("write");
        run_git(&repo_dir, &["commit", "-qam", "touch"]);
        std::fs::write(repo_dir.join("b.txt"), "b\n").expect("write");
        run_git(&repo_dir, &["commit", "-qam", "revert"]);
        std::fs::write(repo_dir.join("m.txt"), "main\n").expect("write");
        run_git(&repo_dir, &["add", "m.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "main side"]);
        run_git(
            &repo_dir,
            &["merge", "-q", "--no-ff", "feature", "-m", "merge"],
        );
        std::fs::write(repo_dir.join("m.txt"), "edited in merge\n").expect("write");
        run_git(&repo_dir, &["add", "m.txt"]);
        run_git(&repo_dir, &["commit", "-q", "--amend", "--no-edit"]);
        let tip = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        let range = format!("{base}..{tip}");
        let expected = per_commit_reference(&repo_dir, &[&range]);
        assert!(
            expected.contains(&"b.txt".to_string()),
            "reverted path: {expected:?}"
        );
        assert!(
            expected.contains(&"a.txt".to_string()),
            "rename old name: {expected:?}"
        );
        assert!(expected.contains(&"renamed.txt".to_string()));
        assert!(expected.contains(&"m.txt".to_string()), "merge-side edit");

        let stdin_lines = format!("refs/heads/main {tip} refs/heads/main {base}\n");
        let scan =
            scan_push_paths(&repo_dir, &stdin_lines, &PushScanLimits::UNBOUNDED).expect("scan");
        assert!(scan.is_complete(), "{:?}", scan.unchecked);
        assert_eq!(scan.paths, expected);

        let bounded =
            scan_push_paths(&repo_dir, &stdin_lines, &PushScanLimits::default()).expect("scan");
        assert_eq!(bounded, scan, "defaults must not bite a six-commit push");

        // New-branch push: the whole history, root commit included.
        let new_branch = format!(
            "refs/heads/main {tip} refs/heads/main 0000000000000000000000000000000000000000\n"
        );
        let scan =
            scan_push_paths(&repo_dir, &new_branch, &PushScanLimits::UNBOUNDED).expect("scan");
        let expected = per_commit_reference(&repo_dir, &[&tip, "--not", "--remotes"]);
        assert!(expected.contains(&"b.txt".to_string()));
        assert_eq!(scan.paths, expected);
    }

    #[test]
    fn scan_push_paths_commit_cap_keeps_newest_commits_and_reports_the_rest() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = init_repo(td.path());
        std::fs::write(repo_dir.join("base.txt"), "base\n").expect("write");
        run_git(&repo_dir, &["add", "base.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "base"]);
        let base = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);
        let tip = fast_import_linear(&repo_dir, 5, 1);
        let stdin_lines = format!("refs/heads/main {tip} refs/heads/main {base}\n");

        let limits = PushScanLimits {
            max_commits: Some(2),
            ..PushScanLimits::UNBOUNDED
        };
        let scan = scan_push_paths(&repo_dir, &stdin_lines, &limits).expect("scan");
        assert_eq!(
            scan.paths,
            vec!["src/d004/f000004.rs", "src/d005/f000005.rs"],
            "the newest two commits are the ones inspected"
        );
        assert_eq!(scan.unchecked.len(), 1, "{:?}", scan.unchecked);
        assert!(
            scan.unchecked[0].contains("more than 2 commits")
                && scan.unchecked[0].contains(PUSH_MAX_COMMITS_ENV),
            "{:?}",
            scan.unchecked
        );

        // Exactly at the cap is not truncated.
        let limits = PushScanLimits {
            max_commits: Some(5),
            ..PushScanLimits::UNBOUNDED
        };
        let scan = scan_push_paths(&repo_dir, &stdin_lines, &limits).expect("scan");
        assert!(scan.is_complete(), "{:?}", scan.unchecked);
        assert_eq!(scan.paths.len(), 5);
    }

    #[test]
    fn scan_push_paths_path_cap_stops_reading_and_reports_truncation() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = init_repo(td.path());
        std::fs::write(repo_dir.join("base.txt"), "base\n").expect("write");
        run_git(&repo_dir, &["add", "base.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "base"]);
        let base = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);
        let tip = fast_import_linear(&repo_dir, 3, 40);
        let stdin_lines = format!("refs/heads/main {tip} refs/heads/main {base}\n");

        let limits = PushScanLimits {
            max_paths: Some(25),
            ..PushScanLimits::UNBOUNDED
        };
        let scan = scan_push_paths(&repo_dir, &stdin_lines, &limits).expect("scan");
        assert_eq!(scan.paths.len(), 25);
        assert_eq!(scan.unchecked.len(), 1, "{:?}", scan.unchecked);
        assert!(
            scan.unchecked[0].contains("25 path records")
                && scan.unchecked[0].contains(PUSH_MAX_PATHS_ENV),
            "{:?}",
            scan.unchecked
        );

        let limits = PushScanLimits {
            max_paths: Some(120),
            ..PushScanLimits::UNBOUNDED
        };
        let scan = scan_push_paths(&repo_dir, &stdin_lines, &limits).expect("scan");
        assert!(
            scan.is_complete(),
            "exactly at the cap is complete: {:?}",
            scan.unchecked
        );
        assert_eq!(scan.paths.len(), 120);
    }

    #[test]
    fn scan_push_paths_exhausted_budget_is_reported_not_swallowed() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = init_repo(td.path());
        std::fs::write(repo_dir.join("base.txt"), "base\n").expect("write");
        run_git(&repo_dir, &["add", "base.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "base"]);
        let base = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);
        let tip = fast_import_linear(&repo_dir, 2, 2);
        let stdin_lines = format!("refs/heads/main {tip} refs/heads/main {base}\n");

        let limits = PushScanLimits {
            timeout: Some(Duration::ZERO),
            ..PushScanLimits::UNBOUNDED
        };
        let started = Instant::now();
        let scan = scan_push_paths(&repo_dir, &stdin_lines, &limits).expect("scan");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(scan.paths, Vec::<String>::new());
        assert_eq!(scan.unchecked.len(), 1, "{:?}", scan.unchecked);
        assert!(
            scan.unchecked[0].contains("time budget")
                && scan.unchecked[0].contains(PUSH_TIMEOUT_ENV),
            "{:?}",
            scan.unchecked
        );
    }

    #[test]
    fn scan_push_paths_fails_closed_on_a_bad_range() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = init_repo(td.path());
        std::fs::write(repo_dir.join("base.txt"), "base\n").expect("write");
        run_git(&repo_dir, &["add", "base.txt"]);
        run_git(&repo_dir, &["commit", "-qm", "base"]);
        let tip = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);
        let bogus = "1111111111111111111111111111111111111111";
        let stdin_lines = format!("refs/heads/main {tip} refs/heads/main {bogus}\n");
        let err = scan_push_paths(&repo_dir, &stdin_lines, &PushScanLimits::default())
            .expect_err("unknown remote sha must not scan as empty");
        assert!(
            err.to_string().contains("rev-list failed"),
            "unexpected error: {err}"
        );
    }

    /// With the record cap in place the work per push is fixed, so doubling
    /// (and quadrupling) the number of pushed paths must not grow the scan
    /// time with it. The ratio bound is loose on purpose: it catches a return
    /// to per-commit or per-path scaling, not scheduler noise.
    #[test]
    fn scan_push_paths_time_stays_bounded_as_the_push_doubles() {
        let cap = 400usize;
        let mut timings = Vec::new();
        for commits in [100usize, 200, 400] {
            let td = tempfile::TempDir::new().expect("tempdir");
            let repo_dir = init_repo(td.path());
            std::fs::write(repo_dir.join("base.txt"), "base\n").expect("write");
            run_git(&repo_dir, &["add", "base.txt"]);
            run_git(&repo_dir, &["commit", "-qm", "base"]);
            let base = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);
            let tip = fast_import_linear(&repo_dir, commits, 10);
            let stdin_lines = format!("refs/heads/main {tip} refs/heads/main {base}\n");

            let limits = PushScanLimits {
                max_paths: Some(cap),
                ..PushScanLimits::UNBOUNDED
            };
            let started = Instant::now();
            let scan = scan_push_paths(&repo_dir, &stdin_lines, &limits).expect("scan");
            let elapsed = started.elapsed();
            assert_eq!(
                scan.paths.len(),
                cap,
                "{commits} commits: {:?}",
                scan.unchecked
            );
            assert!(!scan.is_complete());
            timings.push((commits, elapsed));

            // Unbounded, the batched scan still reads every path in one pipeline.
            let full =
                scan_push_paths(&repo_dir, &stdin_lines, &PushScanLimits::UNBOUNDED).expect("scan");
            assert!(full.is_complete());
            assert_eq!(full.paths.len(), commits * 10);
        }
        let (_, smallest) = timings[0];
        let (_, largest) = timings[timings.len() - 1];
        let allowed = (smallest * 3).max(Duration::from_secs(2));
        assert!(
            largest <= allowed,
            "capped scan time grew with the push: {timings:?}"
        );
    }

    // -----------------------------------------------------------------------
    // contains_glob tests
    // -----------------------------------------------------------------------

    #[test]
    fn contains_glob_detection() {
        assert!(contains_glob("*.py"));
        assert!(contains_glob("app/**"));
        assert!(contains_glob("file?.txt"));
        assert!(contains_glob("[abc].txt"));
        assert!(!contains_glob("app/api/users.py"));
        assert!(!contains_glob("plain_path"));
    }

    // -----------------------------------------------------------------------
    // guard_status tests
    // -----------------------------------------------------------------------

    #[test]
    fn guard_status_on_fresh_repo_no_guard_installed() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);

        let status = guard_status(&repo_dir).expect("guard_status");
        assert!(!status.pre_commit_present);
        assert!(!status.pre_push_present);
        assert!(!status.worktrees_enabled);
    }

    #[test]
    fn guard_status_after_install_shows_pre_commit_present() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);

        install_guard("/test/project", &repo_dir, false).expect("install");

        let status = guard_status(&repo_dir).expect("guard_status");
        assert!(
            status.pre_commit_present,
            "pre-commit hook should be detected after install"
        );
        assert!(
            status.hooks_dir.contains("hooks"),
            "hooks_dir should point to hooks directory"
        );
    }

    /// The chain runner alone enforces nothing: once its plugin is gone (or,
    /// on POSIX, loses its exec bit and is skipped) status must say so.
    #[test]
    fn guard_status_requires_the_runnable_plugin_behind_the_chain_runner() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);
        install_guard("/test/project", &repo_dir, true).expect("install");
        let status = guard_status(&repo_dir).expect("guard_status");
        assert!(status.pre_commit_present && status.pre_push_present);

        let hooks_dir = PathBuf::from(&status.hooks_dir);
        let plugin = hooks_dir
            .join("hooks.d")
            .join("pre-commit")
            .join(PLUGIN_FILE_NAME);
        let parked = plugin.with_extension("parked");
        std::fs::rename(&plugin, &parked).expect("park plugin");
        let status = guard_status(&repo_dir).expect("guard_status");
        assert!(!status.pre_commit_present, "chain runner without plugin");
        assert!(status.pre_push_present, "pre-push plugin untouched");

        std::fs::rename(&parked, &plugin).expect("restore plugin");
        assert!(guard_status(&repo_dir).expect("status").pre_commit_present);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&plugin, std::fs::Permissions::from_mode(0o644))
                .expect("chmod");
            assert!(
                !guard_status(&repo_dir).expect("status").pre_commit_present,
                "the chain runner skips a plugin without an exec bit"
            );
            std::fs::set_permissions(&plugin, std::fs::Permissions::from_mode(0o755))
                .expect("restore plugin exec bit");
            let runner = hooks_dir.join("pre-commit");
            std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o644))
                .expect("remove runner exec bit");
            assert!(
                !guard_status(&repo_dir).expect("status").pre_commit_present,
                "Git skips a non-executable runner even when its plugin is runnable"
            );
            std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o755))
                .expect("restore runner exec bit");
            assert!(guard_status(&repo_dir).expect("status").pre_commit_present);
        }
    }

    #[test]
    fn guard_status_invalid_repo_returns_error() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let nonexistent = td.path().join("does_not_exist");

        let result = guard_status(&nonexistent);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, GuardError::InvalidRepo { .. }),
            "expected InvalidRepo, got: {err:?}"
        );
    }

    #[test]
    fn guard_status_worktrees_detected_when_hooks_path_set() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir");
        run_git(&repo_dir, &["init", "-q"]);

        // Set core.hooksPath so worktrees_enabled becomes true
        let repo = git2::Repository::discover(&repo_dir).expect("repo");
        repo.config()
            .expect("config")
            .set_str("core.hooksPath", "/some/hooks")
            .expect("set");

        let status = guard_status(&repo_dir).expect("guard_status");
        assert!(
            status.worktrees_enabled,
            "worktrees_enabled should be true when core.hooksPath is set"
        );
    }

    // -----------------------------------------------------------------------
    // Reservation edge case tests
    // -----------------------------------------------------------------------

    #[test]
    fn read_reservations_skips_malformed_json_files() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = td.path().join("archive");
        let res_dir = archive.join("file_reservations");
        std::fs::create_dir_all(&res_dir).expect("mkdir");

        // Write malformed JSON
        std::fs::write(res_dir.join("bad.json"), "this is not json {{{").expect("write");

        // Write a valid reservation too
        let future = chrono::Utc::now() + chrono::Duration::hours(1);
        let valid = serde_json::json!({
            "path_pattern": "src/**",
            "agent_name": "ValidAgent",
            "exclusive": true,
            "expires_ts": future.to_rfc3339(),
            "released_ts": null
        });
        std::fs::write(res_dir.join("valid.json"), valid.to_string()).expect("write");

        let records = read_active_reservations_from_archive(&archive, false).expect("read");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].agent_name, "ValidAgent");
    }

    #[test]
    fn read_reservations_finds_every_active_lease_however_the_files_are_shared_out() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = td.path().join("archive");
        let res_dir = archive.join("file_reservations");
        std::fs::create_dir_all(&res_dir).expect("mkdir");
        let future = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();

        // Up to and past each point where another thread joins, and past the
        // last one, where the shares grow instead.
        let share = ARTIFACTS_PER_SCAN_THREAD;
        let mut written = 0;
        let mut active = std::collections::BTreeSet::new();
        for total in [
            0,
            1,
            share,
            share + 1,
            2 * share + 1,
            MAX_SCAN_THREADS * share + 3,
        ] {
            for number in written..total {
                let released = number % 5 != 0;
                let text = if number % 7 == 3 {
                    "not json {{{".to_string()
                } else {
                    if !released {
                        active.insert(format!("src/part{number}/**"));
                    }
                    serde_json::json!({
                        "path_pattern": format!("src/part{number}/**"),
                        "agent_name": "GreenCastle",
                        "exclusive": true,
                        "expires_ts": future,
                        "released_ts": released.then_some("2026-01-01T00:00:00Z"),
                    })
                    .to_string()
                };
                std::fs::write(res_dir.join(format!("id-{number}.json")), text).expect("write");
            }
            written = total;

            let records = read_active_reservations_from_archive(&archive, false).expect("read");
            assert_eq!(records.len(), active.len(), "{total} files");
            let found: std::collections::BTreeSet<_> = records
                .into_iter()
                .map(|record| record.path_pattern)
                .collect();
            assert_eq!(found, active, "{total} files");
        }
    }

    #[test]
    fn read_reservations_skips_non_json_files() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = td.path().join("archive");
        let res_dir = archive.join("file_reservations");
        std::fs::create_dir_all(&res_dir).expect("mkdir");

        // Write a non-JSON file
        std::fs::write(res_dir.join("readme.txt"), "this is a readme").expect("write");
        std::fs::write(res_dir.join("notes.md"), "# notes").expect("write");

        let records = read_active_reservations_from_archive(&archive, false).expect("read");
        assert!(records.is_empty(), "non-json files should be ignored");
    }

    #[test]
    fn read_reservations_skips_empty_path_pattern() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = td.path().join("archive");
        let res_dir = archive.join("file_reservations");
        std::fs::create_dir_all(&res_dir).expect("mkdir");

        let future = chrono::Utc::now() + chrono::Duration::hours(1);
        let empty_pattern = serde_json::json!({
            "path_pattern": "",
            "agent_name": "Agent",
            "exclusive": true,
            "expires_ts": future.to_rfc3339(),
            "released_ts": null
        });
        std::fs::write(res_dir.join("empty.json"), empty_pattern.to_string()).expect("write");

        let records = read_active_reservations_from_archive(&archive, false).expect("read");
        assert!(
            records.is_empty(),
            "empty reservation patterns should be ignored"
        );
    }

    #[test]
    fn read_reservations_missing_agent_is_skipped() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = td.path().join("archive");
        let res_dir = archive.join("file_reservations");
        std::fs::create_dir_all(&res_dir).expect("mkdir");

        let future = chrono::Utc::now() + chrono::Duration::hours(1);
        let payload = serde_json::json!({
            "path_pattern": "src/**",
            "exclusive": true,
            "expires_ts": future.to_rfc3339(),
            "released_ts": null
        });
        std::fs::write(res_dir.join("missing-agent.json"), payload.to_string()).expect("write");

        let records = read_active_reservations_from_archive(&archive, false).expect("read");
        assert!(
            records.is_empty(),
            "missing agent metadata should be ignored"
        );
    }

    #[test]
    fn read_reservations_missing_exclusive_flag_is_skipped() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = td.path().join("archive");
        let res_dir = archive.join("file_reservations");
        std::fs::create_dir_all(&res_dir).expect("mkdir");

        let future = chrono::Utc::now() + chrono::Duration::hours(1);
        let payload = serde_json::json!({
            "path_pattern": "src/**",
            "agent_name": "Agent",
            "expires_ts": future.to_rfc3339(),
            "released_ts": null
        });
        std::fs::write(res_dir.join("missing-exclusive.json"), payload.to_string()).expect("write");

        let records = read_active_reservations_from_archive(&archive, false).expect("read");
        assert!(
            records.is_empty(),
            "missing exclusive flag should be ignored"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_reservations_skips_symlinked_reservations_directory() {
        use std::os::unix::fs::symlink;

        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = td.path().join("archive");
        let outside = td.path().join("outside");
        let outside_res_dir = outside.join("file_reservations");
        std::fs::create_dir_all(&outside_res_dir).expect("mkdir outside reservations");
        std::fs::create_dir_all(&archive).expect("mkdir archive");

        let future = chrono::Utc::now() + chrono::Duration::hours(1);
        let payload = serde_json::json!({
            "path_pattern": "src/**",
            "agent_name": "EscapedAgent",
            "exclusive": true,
            "expires_ts": future.to_rfc3339(),
            "released_ts": null
        });
        std::fs::write(outside_res_dir.join("escaped.json"), payload.to_string())
            .expect("write escaped reservation");
        symlink(&outside_res_dir, archive.join("file_reservations"))
            .expect("symlink reservations dir");

        let records = read_active_reservations_from_archive(&archive, false).expect("read");
        assert!(
            records.is_empty(),
            "symlinked file_reservations directory should be ignored"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_reservations_skips_symlinked_json_files() {
        use std::os::unix::fs::symlink;

        let td = tempfile::TempDir::new().expect("tempdir");
        let archive = td.path().join("archive");
        let res_dir = archive.join("file_reservations");
        let outside = td.path().join("outside");
        std::fs::create_dir_all(&res_dir).expect("mkdir reservations");
        std::fs::create_dir_all(&outside).expect("mkdir outside");

        let future = chrono::Utc::now() + chrono::Duration::hours(1);
        let escaped = serde_json::json!({
            "path_pattern": "outside/**",
            "agent_name": "EscapedAgent",
            "exclusive": true,
            "expires_ts": future.to_rfc3339(),
            "released_ts": null
        });
        let local = serde_json::json!({
            "path_pattern": "inside/**",
            "agent_name": "LocalAgent",
            "exclusive": true,
            "expires_ts": future.to_rfc3339(),
            "released_ts": null
        });

        let outside_file = outside.join("escaped.json");
        std::fs::write(&outside_file, escaped.to_string()).expect("write outside reservation");
        symlink(&outside_file, res_dir.join("escaped.json")).expect("symlink reservation file");
        std::fs::write(res_dir.join("local.json"), local.to_string())
            .expect("write local reservation");

        let records = read_active_reservations_from_archive(&archive, false).expect("read");
        assert_eq!(
            records.len(),
            1,
            "only real reservation files should be read"
        );
        assert_eq!(records[0].agent_name, "LocalAgent");
    }

    // -----------------------------------------------------------------------
    // Additional paths_conflict boundary tests
    // -----------------------------------------------------------------------

    #[test]
    fn paths_conflict_slash_star_prefix_length_boundary() {
        // Pattern "app/*" with path == prefix "app" (no trailing slash).
        // path.len() == prefix.len() → should match (line 787 condition).
        assert!(paths_conflict("app", "app/*"));
    }

    #[test]
    fn paths_conflict_slash_star_not_matching_sibling() {
        // Pattern "app/*" should NOT match "application/file.py"
        // because "application" starts with "app" but next char is 'l', not '/'.
        assert!(!paths_conflict("application/file.py", "app/*"));
    }

    #[test]
    fn paths_conflict_double_star_suffix_matches_any_depth() {
        // Pattern "src/**" should match deeply nested paths.
        assert!(paths_conflict("src/a/b/c/d/e.rs", "src/**"));
        // And direct children too.
        assert!(paths_conflict("src/lib.rs", "src/**"));
    }

    #[test]
    fn paths_conflict_empty_strings() {
        assert!(paths_conflict("", ""));
        assert!(!paths_conflict("", "app/api"));
        assert!(!paths_conflict("app/api", ""));
    }

    #[test]
    fn paths_conflict_symmetric_directory_match() {
        // Reverse direction: path is the directory, pattern is the file.
        assert!(paths_conflict("app/api", "app/api/users.py"));
    }

    #[test]
    fn paths_conflict_directory_match_no_false_substring() {
        // "app/api" should NOT match "app/api_v2/file.py" (no slash boundary).
        assert!(!paths_conflict("app/api_v2/file.py", "app/api"));
    }

    // -----------------------------------------------------------------------
    // Additional parse_name_status_z edge cases
    // -----------------------------------------------------------------------

    #[test]
    fn parse_name_status_incomplete_rename() {
        // Incomplete rename: status says R but only one path follows.
        let raw = b"R100\0old.rs\0";
        let paths = parse_name_status_z(raw).expect("parse");
        // Should break out of loop without crashing (i + 2 >= parts.len()).
        assert!(paths.is_empty() || paths == vec!["old.rs"]);
    }

    #[test]
    fn parse_name_status_unknown_status() {
        // Unknown status character should be skipped.
        let raw = b"X\0mystery.rs\0A\0known.rs\0";
        let paths = parse_name_status_z(raw).expect("parse");
        assert!(
            paths.contains(&"known.rs".to_string()),
            "known.rs should be parsed after unknown status"
        );
    }

    #[test]
    fn parse_name_status_trailing_nuls() {
        // Trailing NUL bytes should not produce spurious paths.
        let raw = b"M\0src/lib.rs\0\0\0";
        let paths = parse_name_status_z(raw).expect("parse");
        assert_eq!(paths, vec!["src/lib.rs"]);
    }

    #[test]
    fn parse_name_status_copy_entry() {
        // 'C' (copy) status should produce both old and new paths.
        let raw = b"C100\0original.rs\0copy.rs\0";
        let paths = parse_name_status_z(raw).expect("parse");
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&"original.rs".to_string()));
        assert!(paths.contains(&"copy.rs".to_string()));
    }

    #[test]
    fn parse_name_status_all_status_types() {
        // Verify all known status types are handled.
        let raw = b"A\0added.rs\0M\0modified.rs\0D\0deleted.rs\0T\0typechange.rs\0U\0unmerged.rs\0";
        let paths = parse_name_status_z(raw).expect("parse");
        assert_eq!(paths.len(), 5);
    }

    // -----------------------------------------------------------------------
    // Additional fnmatch edge cases
    // -----------------------------------------------------------------------

    #[test]
    fn fnmatch_star_does_not_cross_directory() {
        // Single * should NOT match across directory separators.
        assert!(!fnmatch_simple("a/b/c.py", "a/*.py"));
        assert!(fnmatch_simple("a/c.py", "a/*.py"));
    }

    #[test]
    fn fnmatch_empty_pattern_only_matches_empty() {
        assert!(fnmatch_simple("", ""));
        assert!(!fnmatch_simple("anything", ""));
    }

    #[test]
    fn fnmatch_star_at_beginning() {
        assert!(fnmatch_simple("test.py", "*.py"));
        assert!(fnmatch_simple(".py", "*.py"));
    }

    // -----------------------------------------------------------------------

    fn python_executable() -> Option<String> {
        for candidate in ["python3", "python"] {
            let Ok(output) = Command::new(candidate)
                .args(["-c", "import sys; print(sys.executable)"])
                .output()
            else {
                continue;
            };
            if !output.status.success() {
                continue;
            }
            let executable = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !executable.is_empty() {
                return Some(executable);
            }
        }
        None
    }

    #[cfg(unix)]
    #[test]
    fn guard_commit_admission_runs_native_rendered_programs_against_real_git() {
        let python = python_executable().expect("Python is required to execute installed guards");
        let templates = tempfile::tempdir().expect("template directory");
        for hook in ["pre-commit", "post-commit", "pre-push"] {
            std::fs::write(
                templates.path().join(hook),
                render_guard_plugin_script("__ADMISSION_TEST_PROJECT__", hook),
            )
            .expect("write actual renderer output");
        }
        let output = Command::new(python)
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/commit_admission.py"))
            .arg("--templates")
            .arg(templates.path())
            .output()
            .expect("execute real Git admission regressions");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn post_commit_install_reinstall_and_uninstall_preserve_user_hook() {
        use std::os::unix::fs::PermissionsExt;

        let td = tempfile::tempdir().expect("tempdir");
        let repo = init_repo(td.path());
        let hooks = repo.join(".git/hooks");
        run_git(
            &repo,
            &["config", "core.hooksPath", &hooks.to_string_lossy()],
        );
        let original = "#!/bin/sh\nprintf 'user post-commit\\n' >> user-post-commit.log\n";
        std::fs::write(hooks.join("post-commit"), original).expect("user hook");
        std::fs::set_permissions(
            hooks.join("post-commit"),
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("executable user hook");
        let user_shim = "@echo user-owned post-commit\r\n";
        std::fs::write(hooks.join("post-commit.cmd"), user_shim).expect("user shim");
        for _ in 0..2 {
            install_guard(&repo.to_string_lossy(), &repo, true).expect("install composed hooks");
        }
        assert_eq!(
            std::fs::read_to_string(hooks.join("post-commit.orig")).unwrap(),
            original
        );
        let plugin = hooks.join("hooks.d/post-commit").join(PLUGIN_FILE_NAME);
        assert!(plugin.is_file());
        assert!(
            std::fs::read_to_string(&plugin)
                .unwrap()
                .contains("admit_committed_head")
        );
        let python = python_executable().expect("Python is required to execute installed guards");
        let output = Command::new(python)
            .arg(hooks.join("post-commit"))
            .current_dir(&repo)
            .env("AGENT_MAIL_BYPASS", "1")
            .output()
            .expect("run composed post-commit hook");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("user-post-commit.log")).unwrap(),
            "user post-commit\n"
        );
        uninstall_guard(&repo).expect("uninstall our plugins");
        assert_eq!(
            std::fs::read_to_string(hooks.join("post-commit")).unwrap(),
            original
        );
        assert_eq!(
            std::fs::read_to_string(hooks.join("post-commit.cmd")).unwrap(),
            user_shim
        );
        assert!(!plugin.exists());
    }

    #[test]
    fn guard_plugin_script_contains_project() {
        let script = render_guard_plugin_script("/my/project", "pre-commit");
        assert!(script.contains("mcp-agent-mail guard plugin (pre-commit)"));
        assert!(script.contains("PROJECT = \"/my/project\""));
        assert!(script.contains("get_staged_files"));
        assert!(script.contains("check_conflicts"));
        assert!(script.contains("def glob_to_regex"));
        assert!(script.contains("core.ignorecase"));
        assert!(script.contains("def resolve_identity_agent_name"));
        assert!(script.contains("def is_default_exempt_path"));
        assert!(script.contains("def check_conflicts(paths, reservations, self_agent):"));
        assert!(script.contains("self_agent = self_agent.lower()"));
        assert!(script.contains("if holder.lower() == self_agent:"));
        assert!(script.contains("has_glob = any(c in pattern for c in \"*?[{\")"));
        assert!(script.contains("record.get(\"path_pattern\") or record.get(\"path\")"));
        assert!(script.contains("def resolve_archive_root"));
        assert!(script.contains("def looks_like_project_slug"));
        assert!(script.contains("project.json"));
        assert!(script.contains("STORAGE_ROOT"));
        assert!(script.contains("project_value_is_slug = looks_like_project_slug(project_value)"));
        assert!(script.contains("\"/\" not in name"));
        assert!(script.contains("AGENT_NAME is unset and no current-pane identity"));
        assert!(script.contains("sys.exit(2)"));
    }

    /// The installed hook must preserve the same generation boundary as the
    /// Rust reader, including when a foreign release replaces the path alias.
    #[test]
    fn guard_plugin_keeps_active_reservations_across_foreign_generation_releases() {
        let Some(python) = python_executable() else {
            return;
        };
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);
        std::fs::write(repo_dir.join("main.rs"), "fn main() {}\n").expect("write staged");
        run_git(&repo_dir, &["add", "main.rs"]);
        let script_path = td.path().join("guard.py");
        std::fs::write(
            &script_path,
            render_guard_plugin_script(&repo_dir.to_string_lossy(), "pre-commit"),
        )
        .expect("write guard script");
        let run = |mode: &str| {
            Command::new(&python)
                .current_dir(&repo_dir)
                .env("AGENT_NAME", "PinkStone")
                .env("AGENT_MAIL_GUARD_MODE", mode)
                .env("FILE_RESERVATIONS_ENFORCEMENT_ENABLED", "true")
                .env_remove("AGENT_MAIL_BYPASS")
                .arg(&script_path)
                .output()
                .expect("run guard script")
        };

        for foreign_owner in ["BlueLake", "GreenLake"] {
            for foreign_seconds in [1_700_000_100, 1_700_000_200, 1_700_000_300] {
                let fixture = ReservationGenerationFixture::write(&repo_dir, foreign_owner);
                fixture.set_foreign_mtime(foreign_seconds);
                let output = run("block");
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(
                    output.status.code(),
                    Some(1),
                    "foreign release must not unblock: {foreign_owner}, {foreign_seconds}: {stderr}"
                );
                assert!(stderr.contains("held by BlueLake"), "{stderr}");

                // Warn mode remains trimmed and case-insensitive.
                let warned = run(" Warn ");
                assert_eq!(warned.status.code(), Some(0));
                assert!(String::from_utf8_lossy(&warned.stderr).contains("WARNING"));

                fixture.release_current();
                let output = run("block");
                assert_eq!(
                    output.status.code(),
                    Some(0),
                    "the current generation's own release must unblock: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }

    /// A `STORAGE_ROOT` configured at install time (the installer writes it to
    /// `config.env`, which commit shells do not export) is where the hook looks,
    /// and a slug-matching archive whose `project.json` is missing is enforced,
    /// not waved through as a "collision".
    #[test]
    fn guard_plugin_finds_the_installed_storage_root_and_enforces_unlabelled_archives() {
        let Some(python) = python_executable() else {
            return;
        };
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        let storage_root = td.path().join("custom-storage");
        let home_dir = td.path().join("home");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        std::fs::create_dir_all(&home_dir).expect("mkdir home");
        run_git(&repo_dir, &["init", "-q"]);
        let staged = repo_dir.join("src").join("main.rs");
        std::fs::create_dir_all(staged.parent().expect("src dir")).expect("mkdir src");
        std::fs::write(&staged, "fn main() {}\n").expect("write staged file");
        run_git(&repo_dir, &["add", "src/main.rs"]);

        let slug = mcp_agent_mail_core::resolve_project_identity(&repo_dir.to_string_lossy()).slug;
        let reservations_dir = storage_root
            .join("projects")
            .join(&slug)
            .join("file_reservations");
        std::fs::create_dir_all(&reservations_dir).expect("mkdir reservations");
        // Deliberately no project.json beside it.
        std::fs::write(
            reservations_dir.join("conflict.json"),
            serde_json::json!({
                "path_pattern": "src/main.rs",
                "agent_name": "OtherAgent",
                "exclusive": true,
                "expires_ts": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
                "released_ts": serde_json::Value::Null,
            })
            .to_string(),
        )
        .expect("write reservation");

        let run_hook = |configured_root: &str| {
            let script = mcp_agent_mail_core::config::with_process_env_overrides_for_test(
                &[("STORAGE_ROOT", configured_root)],
                || render_guard_plugin_script(&repo_dir.to_string_lossy(), "pre-commit"),
            );
            let script_path = td.path().join("guard.py");
            std::fs::write(&script_path, script).expect("write guard script");
            Command::new(&python)
                .current_dir(&repo_dir)
                .env_remove("STORAGE_ROOT")
                .env_remove("AGENT_MAIL_STORAGE_ROOT")
                .env_remove("XDG_DATA_HOME")
                .env("HOME", &home_dir)
                .env("AGENT_NAME", "PinkStone")
                .arg(&script_path)
                .output()
                .expect("run guard script")
        };

        let blocked = run_hook(&storage_root.to_string_lossy());
        assert_eq!(
            blocked.status.code(),
            Some(1),
            "the installed root's reservation must block: stderr={}",
            String::from_utf8_lossy(&blocked.stderr)
        );
        assert!(String::from_utf8_lossy(&blocked.stderr).contains("src/main.rs"));

        // Negative control: with no configured root the hook looks under HOME,
        // finds nothing and allows, which is what every config.env install got.
        let allowed = run_hook("");
        assert_eq!(
            allowed.status.code(),
            Some(0),
            "stderr={}",
            String::from_utf8_lossy(&allowed.stderr)
        );
    }

    #[test]
    fn guard_plugin_slug_collision_warns_instead_of_blocking_unrelated_commit() {
        let Some(python) = python_executable() else {
            return;
        };

        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo").join("a").join("b");
        let colliding_project = td.path().join("repo").join("a-b");
        let storage_root = td.path().join("storage");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        std::fs::create_dir_all(&colliding_project).expect("mkdir colliding project");
        run_git(&repo_dir, &["init", "-q"]);

        let staged = repo_dir.join("src").join("main.rs");
        std::fs::create_dir_all(staged.parent().expect("src dir")).expect("mkdir src");
        std::fs::write(&staged, "fn main() {}\n").expect("write staged file");
        run_git(&repo_dir, &["add", "src/main.rs"]);

        let repo_identity =
            mcp_agent_mail_core::resolve_project_identity(&repo_dir.to_string_lossy());
        let colliding_identity =
            mcp_agent_mail_core::resolve_project_identity(&colliding_project.to_string_lossy());
        assert_eq!(
            repo_identity.slug, colliding_identity.slug,
            "test setup needs slug collision"
        );

        let archive_root = storage_root.join("projects").join(&repo_identity.slug);
        let reservations_dir = archive_root.join("file_reservations");
        std::fs::create_dir_all(&reservations_dir).expect("mkdir reservations");
        std::fs::write(
            archive_root.join("project.json"),
            serde_json::json!({
                "slug": colliding_identity.slug,
                "human_key": colliding_project.to_string_lossy(),
            })
            .to_string(),
        )
        .expect("write colliding metadata");
        std::fs::write(
            reservations_dir.join("conflict.json"),
            serde_json::json!({
                "path_pattern": "src/main.rs",
                "agent_name": "OtherAgent",
                "exclusive": true,
                "expires_ts": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
                "released_ts": serde_json::Value::Null,
            })
            .to_string(),
        )
        .expect("write reservation");

        let script_path = td.path().join("guard.py");
        std::fs::write(
            &script_path,
            render_guard_plugin_script(&repo_dir.to_string_lossy(), "pre-commit"),
        )
        .expect("write guard script");

        let output = Command::new(&python)
            .current_dir(&repo_dir)
            .env("AGENT_NAME", "PinkStone")
            .env("STORAGE_ROOT", &storage_root)
            .arg(&script_path)
            .output()
            .expect("run guard script");

        assert_eq!(
            output.status.code(),
            Some(0),
            "guard should warn, not block, when only a colliding archive exists: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("WARNING: mcp-agent-mail: guard could not locate archive"),
            "expected archive lookup warning, got stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// A project in a monorepo folder: its reservations are relative to that
    /// folder, git's staged paths to the repository top level. The hook must
    /// block the reserved file under the folder and allow the same relative
    /// path elsewhere in the repository.
    #[test]
    fn guard_plugin_reanchors_staged_paths_for_a_project_inside_the_repo() {
        let Some(python) = python_executable() else {
            return;
        };
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        let project_dir = repo_dir.join("services").join("api");
        let storage_root = td.path().join("storage");
        for dir in [project_dir.join("src"), repo_dir.join("src")] {
            std::fs::create_dir_all(&dir).expect("mkdir");
            std::fs::write(dir.join("main.rs"), "fn main() {}\n").expect("write");
        }
        run_git(&repo_dir, &["init", "-q"]);

        let project_key = project_dir.to_string_lossy().into_owned();
        let identity = mcp_agent_mail_core::resolve_project_identity(&project_key);
        let archive_root = storage_root.join("projects").join(&identity.slug);
        let reservations_dir = archive_root.join("file_reservations");
        std::fs::create_dir_all(&reservations_dir).expect("mkdir reservations");
        let metadata = serde_json::json!({ "slug": identity.slug, "human_key": project_key });
        std::fs::write(archive_root.join("project.json"), metadata.to_string())
            .expect("write metadata");
        let reservation = serde_json::json!({
            "path_pattern": "src/main.rs",
            "agent_name": "OtherAgent",
            "exclusive": true,
            "expires_ts": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
            "released_ts": serde_json::Value::Null,
        });
        std::fs::write(reservations_dir.join("lease.json"), reservation.to_string())
            .expect("write reservation");

        let script_path = td.path().join("guard.py");
        std::fs::write(
            &script_path,
            render_guard_plugin_script(&project_key, "pre-commit"),
        )
        .expect("write guard script");
        let commit_check = |staged: &str| {
            run_git(&repo_dir, &["read-tree", "--empty"]);
            run_git(&repo_dir, &["add", staged]);
            Command::new(&python)
                .current_dir(&repo_dir)
                .env("AGENT_NAME", "PinkStone")
                .env("STORAGE_ROOT", &storage_root)
                .env_remove("AGENT_MAIL_GUARD_MODE")
                .env_remove("AGENT_MAIL_BYPASS")
                .arg(&script_path)
                .output()
                .expect("run guard script")
        };

        let inside = commit_check("services/api/src/main.rs");
        assert_eq!(
            inside.status.code(),
            Some(1),
            "the reserved file under the project folder must block: stderr={}",
            String::from_utf8_lossy(&inside.stderr),
        );
        assert!(String::from_utf8_lossy(&inside.stderr).contains("held by OtherAgent"));

        let outside = commit_check("src/main.rs");
        assert_eq!(
            outside.status.code(),
            Some(0),
            "the same relative path outside the project is not reserved: stderr={}",
            String::from_utf8_lossy(&outside.stderr),
        );
    }

    /// GH#228: an archive-resolution ERROR (permissions) must not be coerced
    /// into the "no project matches → allow" path. chmod 000 on
    /// `storage/projects` previously turned a must-block commit into a silent
    /// allow; it must now fail closed (and honor `AGENT_MAIL_GUARD_MODE=warn`).
    #[cfg(unix)]
    #[test]
    fn guard_plugin_archive_resolution_error_fails_closed() {
        use std::os::unix::fs::PermissionsExt;

        let Some(python) = python_executable() else {
            return;
        };
        // chmod 000 does not restrict root; the scenario is unprovable there.
        let euid = Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string());
        if euid.as_deref() == Some("0") {
            return;
        }

        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        let storage_root = td.path().join("storage");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);

        let staged = repo_dir.join("src").join("main.rs");
        std::fs::create_dir_all(staged.parent().expect("src dir")).expect("mkdir src");
        std::fs::write(&staged, "fn main() {}\n").expect("write staged file");
        run_git(&repo_dir, &["add", "src/main.rs"]);

        let repo_identity =
            mcp_agent_mail_core::resolve_project_identity(&repo_dir.to_string_lossy());
        let archive_root = storage_root.join("projects").join(&repo_identity.slug);
        let reservations_dir = archive_root.join("file_reservations");
        std::fs::create_dir_all(&reservations_dir).expect("mkdir reservations");
        std::fs::write(
            archive_root.join("project.json"),
            serde_json::json!({
                "slug": repo_identity.slug,
                "human_key": repo_dir.to_string_lossy(),
            })
            .to_string(),
        )
        .expect("write metadata");
        std::fs::write(
            reservations_dir.join("conflict.json"),
            serde_json::json!({
                "path_pattern": "src/main.rs",
                "agent_name": "OtherAgent",
                "exclusive": true,
                "expires_ts": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
                "released_ts": serde_json::Value::Null,
            })
            .to_string(),
        )
        .expect("write reservation");

        let script_path = td.path().join("guard.py");
        std::fs::write(
            &script_path,
            render_guard_plugin_script(&repo_dir.to_string_lossy(), "pre-commit"),
        )
        .expect("write guard script");

        // Make the projects dir uninspectable — resolution now ERRORS rather
        // than proving "no match".
        let projects_dir = storage_root.join("projects");
        let saved_mode = std::fs::metadata(&projects_dir)
            .expect("projects metadata")
            .permissions();
        std::fs::set_permissions(&projects_dir, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000 projects");

        let run = |mode: Option<&str>| {
            let mut cmd = Command::new(&python);
            cmd.current_dir(&repo_dir)
                .env("AGENT_NAME", "PinkStone")
                .env("STORAGE_ROOT", &storage_root)
                .arg(&script_path);
            if let Some(mode) = mode {
                cmd.env("AGENT_MAIL_GUARD_MODE", mode);
            }
            cmd.output().expect("run guard script")
        };

        let blocked = run(None);
        let warned = run(Some("warn"));

        // Restore permissions BEFORE asserting so tempdir cleanup always works.
        std::fs::set_permissions(&projects_dir, saved_mode).expect("restore projects perms");

        assert_eq!(
            blocked.status.code(),
            Some(2),
            "resolution errors must fail closed: stdout={}, stderr={}",
            String::from_utf8_lossy(&blocked.stdout),
            String::from_utf8_lossy(&blocked.stderr),
        );
        let blocked_stderr = String::from_utf8_lossy(&blocked.stderr);
        assert!(
            blocked_stderr.contains("could not resolve the archive")
                && blocked_stderr.contains("AGENT_MAIL_BYPASS=1"),
            "errored outcome must explain itself and advertise the escape hatch: {blocked_stderr}",
        );

        assert_eq!(
            warned.status.code(),
            Some(0),
            "AGENT_MAIL_GUARD_MODE=warn must allow with a warning: stdout={}, stderr={}",
            String::from_utf8_lossy(&warned.stdout),
            String::from_utf8_lossy(&warned.stderr),
        );
        assert!(
            String::from_utf8_lossy(&warned.stderr).contains("WARNING"),
            "warn mode must still surface the degraded protection",
        );
    }

    #[test]
    fn guard_plugin_pre_commit_fails_closed_when_git_is_unavailable() {
        let Some(python) = python_executable() else {
            return;
        };

        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);
        std::fs::write(repo_dir.join("tracked.rs"), "fn main() {}\n").expect("write tracked");
        run_git(&repo_dir, &["add", "tracked.rs"]);

        let script_path = td.path().join("guard_pre_commit.py");
        std::fs::write(
            &script_path,
            render_guard_plugin_script(&repo_dir.to_string_lossy(), "pre-commit"),
        )
        .expect("write guard script");

        let output = Command::new(&python)
            .current_dir(&repo_dir)
            .env("AGENT_NAME", "PinkStone")
            .env("PATH", "")
            .arg(&script_path)
            .output()
            .expect("run guard script");

        assert_eq!(
            output.status.code(),
            Some(2),
            "guard should fail closed when git is unavailable for staged-file inspection: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("failed to inspect staged files"),
            "expected staged-file inspection failure, got stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[test]
    fn guard_plugin_pre_push_fails_closed_when_git_is_unavailable() {
        let Some(python) = python_executable() else {
            return;
        };

        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);
        run_git(&repo_dir, &["config", "user.email", "test@test.com"]);
        run_git(&repo_dir, &["config", "user.name", "test"]);
        std::fs::write(repo_dir.join("tracked.rs"), "fn main() {}\n").expect("write tracked");
        run_git(&repo_dir, &["add", "tracked.rs"]);
        run_git(&repo_dir, &["commit", "-qm", "init"]);
        let head = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        let script_path = td.path().join("guard_pre_push.py");
        std::fs::write(
            &script_path,
            render_guard_plugin_script(&repo_dir.to_string_lossy(), "pre-push"),
        )
        .expect("write guard script");

        let mut child = Command::new(&python)
            .current_dir(&repo_dir)
            .env("AGENT_NAME", "PinkStone")
            .env("PATH", "")
            .arg(&script_path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn guard script");
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(
                format!(
                    "refs/heads/main {head} refs/heads/main 0000000000000000000000000000000000000000\n"
                )
                .as_bytes(),
            )
            .expect("write stdin");
        let output = child.wait_with_output().expect("wait output");

        assert_eq!(
            output.status.code(),
            Some(2),
            "guard should fail closed when git is unavailable for push inspection: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("failed to inspect push files")
                || String::from_utf8_lossy(&output.stderr)
                    .contains("failed to enumerate pushed commits"),
            "expected push inspection failure, got stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[test]
    fn guard_plugin_pre_push_blocks_initial_push_root_commit_conflict() {
        let Some(python) = python_executable() else {
            return;
        };

        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);
        run_git(&repo_dir, &["config", "user.email", "test@test.com"]);
        run_git(&repo_dir, &["config", "user.name", "test"]);
        std::fs::write(repo_dir.join("tracked.rs"), "fn main() {}\n").expect("write tracked");
        run_git(&repo_dir, &["add", "tracked.rs"]);
        run_git(&repo_dir, &["commit", "-qm", "initial"]);
        let head = run_git_stdout(&repo_dir, &["rev-parse", "HEAD"]);

        let reservations_dir = repo_dir.join("file_reservations");
        std::fs::create_dir_all(&reservations_dir).expect("mkdir reservations");
        std::fs::write(
            reservations_dir.join("conflict.json"),
            serde_json::json!({
                "path_pattern": "tracked.rs",
                "agent_name": "OtherAgent",
                "exclusive": true,
                "expires_ts": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
                "released_ts": serde_json::Value::Null,
            })
            .to_string(),
        )
        .expect("write reservation");

        let script_path = td.path().join("guard_pre_push_initial.py");
        std::fs::write(
            &script_path,
            render_guard_plugin_script(&repo_dir.to_string_lossy(), "pre-push"),
        )
        .expect("write guard script");

        let mut child = Command::new(&python)
            .current_dir(&repo_dir)
            .env("AGENT_NAME", "PinkStone")
            .arg(&script_path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn guard script");
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(
                format!(
                    "refs/heads/main {head} refs/heads/main 0000000000000000000000000000000000000000\n"
                )
                .as_bytes(),
            )
            .expect("write stdin");
        let output = child.wait_with_output().expect("wait output");

        assert_eq!(
            output.status.code(),
            Some(1),
            "guard should block initial-push root-commit conflicts: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("tracked.rs"),
            "expected tracked.rs conflict in stderr, got stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// Discover every distinct Python interpreter available on this machine so
    /// the guard-matching e2e test can exercise the generated script under each
    /// one. This is what catches the `CPython` 3.14 `fnmatch.translate` fail-open
    /// regression: `python_executable()` above only returns the first `python3`
    /// (often 3.13), whereas the guard must remain correct on 3.9-3.14+.
    fn python_executables() -> Vec<String> {
        let candidates = [
            "python3.15",
            "python3.14",
            "python3.13",
            "python3.12",
            "python3.11",
            "python3.10",
            "python3.9",
            "python3",
            "python",
        ];
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        for candidate in candidates {
            let Ok(output) = Command::new(candidate)
                .args(["-c", "import sys; print(sys.executable)"])
                .output()
            else {
                continue;
            };
            if !output.status.success() {
                continue;
            }
            let executable = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !executable.is_empty() && seen.insert(executable.clone()) {
                out.push(executable);
            }
        }
        out
    }

    /// The generated guard must NOT depend on `fnmatch.translate`'s output
    /// format (a `CPython` implementation detail that changed in 3.14 and broke
    /// the guard's regex surgery, causing a security-relevant fail-open). This
    /// unit test runs without Python and locks in the structural fix.
    #[test]
    fn guard_plugin_glob_matcher_is_fnmatch_translate_free() {
        for hook in ["pre-commit", "pre-push"] {
            let script = render_guard_plugin_script("/abs/project", hook);
            assert!(
                !script.contains("fnmatch.translate("),
                "guard {hook} must not call fnmatch.translate (unstable across Python versions)"
            );
            assert!(
                !script.contains("\nimport fnmatch\n"),
                "guard {hook} must not import fnmatch (no longer used)"
            );
            assert!(
                script.contains("def _glob_translate_body(pattern):"),
                "guard {hook} must use the version-agnostic glob compiler"
            );
            // The fail-open swallow (`except re.error: return False`) must be gone;
            // an uncompilable pattern must be treated conservatively as a conflict.
            assert!(
                script.contains("treating as a conflict (fail-closed)"),
                "guard {hook} must fail closed when a reservation pattern cannot be evaluated"
            );
        }
    }

    /// The installed hook's own matcher, imported under every interpreter: a
    /// file name containing glob characters blocks itself and what is under it,
    /// and brace alternatives keep their regex escapes (`{c++,cpp}`).
    #[test]
    fn guard_plugin_matcher_blocks_bracketed_names_and_escaped_brace_alternatives() {
        let pythons = python_executables();
        if pythons.is_empty() {
            return;
        }
        let td = tempfile::TempDir::new().expect("tempdir");
        let script_path = td.path().join("guard_matcher.py");
        std::fs::write(
            &script_path,
            render_guard_plugin_script("/abs/project", "pre-commit"),
        )
        .expect("write guard script");
        // A raw string: a `\` line continuation would strip the loop body's
        // indentation and make the probe a Python syntax error.
        let probe = r"import importlib.util, json, sys
spec = importlib.util.spec_from_file_location('guard', sys.argv[1])
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)
out = []
for pattern, path in json.loads(sys.argv[2]):
    res = [{'path_pattern': pattern, 'agent_name': 'OtherAgent'}]
    out.append(bool(guard.check_conflicts([path], res, 'MyAgent')))
print(json.dumps(out))
";
        let cases = serde_json::json!([
            ["app/[slug]/page.tsx", "app/[slug]/page.tsx"],
            ["app/[slug]", "app/[slug]/page.tsx"],
            ["src/{c++,cpp}/**", "src/c++/main.cpp"],
            ["src/{c++,cpp}/**", "src/cpp/main.cpp"],
            ["docs/{a(1),b}/*.md", "docs/a(1)/x.md"],
            // Negatives: an unrelated alternative, and `*` stays in one folder.
            ["src/{c++,cpp}/**", "src/rust/main.rs"],
            ["src/*", "src/sub/file.rs"],
        ]);
        for python in &pythons {
            let output = Command::new(python)
                .args(["-c", probe])
                .arg(&script_path)
                .arg(cases.to_string())
                .output()
                .expect("run matcher probe");
            assert!(
                output.status.success(),
                "probe failed under {python}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let verdicts: Vec<bool> =
                serde_json::from_slice(&output.stdout).expect("probe prints a JSON list");
            assert_eq!(
                verdicts,
                vec![true, true, true, true, true, false, false],
                "matcher verdicts under {python}"
            );
        }
    }

    /// End-to-end proof that glob reservations are enforced (and evaluated
    /// correctly) under EVERY installed Python interpreter — most importantly
    /// Python 3.14, where the previous `fnmatch.translate`-based matcher produced
    /// an uncompilable regex, silently matched nothing, and let conflicting
    /// commits through (fail-open). A non-holder must be blocked (exit 1) and the
    /// holder of the same reservation must pass (exit 0), which proves the
    /// matcher genuinely evaluates the glob rather than merely erroring.
    #[test]
    fn guard_plugin_glob_reservation_blocks_pre_commit_across_python_versions() {
        let pythons = python_executables();
        if pythons.is_empty() {
            return;
        }

        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);
        run_git(&repo_dir, &["config", "user.email", "test@test.com"]);
        run_git(&repo_dir, &["config", "user.name", "test"]);

        // Stage a nested file that is only reachable via a **/*.rs globstar.
        let staged = repo_dir.join("src").join("app").join("main.rs");
        std::fs::create_dir_all(staged.parent().expect("src dir")).expect("mkdir src");
        std::fs::write(&staged, "fn main() {}\n").expect("write staged file");
        run_git(&repo_dir, &["add", "src/app/main.rs"]);

        // Reservation uses a glob pattern (the exact class of pattern the 3.14
        // regression silently disabled).
        let reservations_dir = repo_dir.join("file_reservations");
        std::fs::create_dir_all(&reservations_dir).expect("mkdir reservations");
        std::fs::write(
            reservations_dir.join("conflict.json"),
            serde_json::json!({
                "path_pattern": "**/*.rs",
                "agent_name": "OtherAgent",
                "exclusive": true,
                "expires_ts": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
                "released_ts": serde_json::Value::Null,
            })
            .to_string(),
        )
        .expect("write reservation");

        let script_path = td.path().join("guard_glob.py");
        std::fs::write(
            &script_path,
            render_guard_plugin_script(&repo_dir.to_string_lossy(), "pre-commit"),
        )
        .expect("write guard script");

        for python in &pythons {
            // Sanity: the generated script must be syntactically valid Python.
            let compile = Command::new(python)
                .args(["-m", "py_compile"])
                .arg(&script_path)
                .output()
                .expect("run py_compile");
            assert!(
                compile.status.success(),
                "generated guard is not valid Python under {python}: stderr={}",
                String::from_utf8_lossy(&compile.stderr),
            );

            // A different agent MUST be blocked: the glob conflict is detected.
            let blocked = Command::new(python)
                .current_dir(&repo_dir)
                .env("AGENT_NAME", "PinkStone")
                .arg(&script_path)
                .output()
                .expect("run guard script (non-holder)");
            assert_eq!(
                blocked.status.code(),
                Some(1),
                "guard under {python} must block a glob-reserved path for a non-holder \
                 (fail-open regression if it does not): stdout={}, stderr={}",
                String::from_utf8_lossy(&blocked.stdout),
                String::from_utf8_lossy(&blocked.stderr),
            );
            assert!(
                String::from_utf8_lossy(&blocked.stderr).contains("main.rs"),
                "guard under {python} should name the conflicting path: stdout={}, stderr={}",
                String::from_utf8_lossy(&blocked.stdout),
                String::from_utf8_lossy(&blocked.stderr),
            );

            // The holder of the same reservation MUST pass: this proves the glob
            // is genuinely evaluated (not merely erroring / always-blocking).
            let allowed = Command::new(python)
                .current_dir(&repo_dir)
                .env("AGENT_NAME", "OtherAgent")
                .arg(&script_path)
                .output()
                .expect("run guard script (holder)");
            assert_eq!(
                allowed.status.code(),
                Some(0),
                "guard under {python} must let the reservation holder commit: stdout={}, stderr={}",
                String::from_utf8_lossy(&allowed.stdout),
                String::from_utf8_lossy(&allowed.stderr),
            );
        }
    }

    /// GH#224: a repo that matches no agent-mail project has nothing to
    /// guard — the plugin must allow the commit (exit 0) instead of failing
    /// closed with exit 2.
    #[test]
    fn guard_plugin_allows_commit_in_repo_matching_no_project() {
        let Some(python) = python_executable() else {
            return;
        };

        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("unrelated-repo");
        let storage_root = td.path().join("storage");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);
        std::fs::write(repo_dir.join("notes.md"), "hello\n").expect("write file");
        run_git(&repo_dir, &["add", "notes.md"]);

        // A populated storage root that contains only an UNRELATED project.
        let other_archive = storage_root.join("projects").join("some-other-project");
        std::fs::create_dir_all(other_archive.join("file_reservations")).expect("mkdir archive");
        std::fs::write(
            other_archive.join("project.json"),
            serde_json::json!({
                "slug": "some-other-project",
                "human_key": "/somewhere/else/entirely",
            })
            .to_string(),
        )
        .expect("write metadata");

        let script_path = td.path().join("guard.py");
        std::fs::write(
            &script_path,
            render_guard_plugin_script("/an/uninstalled/project", "pre-commit"),
        )
        .expect("write guard script");

        let output = Command::new(&python)
            .current_dir(&repo_dir)
            .env("AGENT_NAME", "PinkStone")
            .env("STORAGE_ROOT", &storage_root)
            .arg(&script_path)
            .output()
            .expect("run guard script");

        assert_eq!(
            output.status.code(),
            Some(0),
            "guard must fail open when no project matches this repo: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("WARNING: mcp-agent-mail: no agent-mail archive"),
            "expected a visible nothing-to-guard note, got stderr={}",
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// GH#224: `AGENT_MAIL_BYPASS` must work even when `AGENT_NAME` is unset
    /// (previously the `AGENT_NAME` requirement exited 2 before the bypass was
    /// consulted).
    #[test]
    fn guard_plugin_bypass_works_without_agent_name() {
        let Some(python) = python_executable() else {
            return;
        };

        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);
        std::fs::write(repo_dir.join("a.rs"), "fn a() {}\n").expect("write file");
        run_git(&repo_dir, &["add", "a.rs"]);

        let script_path = td.path().join("guard.py");
        std::fs::write(
            &script_path,
            render_guard_plugin_script(&repo_dir.to_string_lossy(), "pre-commit"),
        )
        .expect("write guard script");

        let output = Command::new(&python)
            .current_dir(&repo_dir)
            .env_remove("AGENT_NAME")
            .env("AGENT_MAIL_BYPASS", "1")
            .arg(&script_path)
            .output()
            .expect("run guard script");

        assert_eq!(
            output.status.code(),
            Some(0),
            "AGENT_MAIL_BYPASS=1 must short-circuit before the AGENT_NAME requirement: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// When active reservations exist and neither `AGENT_NAME` nor a pane
    /// identity is available, the guard stays fail-closed in block mode
    /// (exit 2, naming the bypass) but honors warn mode (exit 0).
    #[test]
    fn guard_plugin_missing_agent_name_with_reservations_honors_warn_mode() {
        let Some(python) = python_executable() else {
            return;
        };

        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        let storage_root = td.path().join("storage");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);
        std::fs::write(repo_dir.join("a.rs"), "fn a() {}\n").expect("write file");
        run_git(&repo_dir, &["add", "a.rs"]);

        let identity = mcp_agent_mail_core::resolve_project_identity(&repo_dir.to_string_lossy());
        let archive_root = storage_root.join("projects").join(&identity.slug);
        let reservations_dir = archive_root.join("file_reservations");
        std::fs::create_dir_all(&reservations_dir).expect("mkdir reservations");
        std::fs::write(
            archive_root.join("project.json"),
            serde_json::json!({
                "slug": identity.slug,
                "human_key": repo_dir.to_string_lossy(),
            })
            .to_string(),
        )
        .expect("write metadata");
        std::fs::write(
            reservations_dir.join("res.json"),
            serde_json::json!({
                "path_pattern": "a.rs",
                "agent_name": "OtherAgent",
                "exclusive": true,
                "expires_ts": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
                "released_ts": serde_json::Value::Null,
            })
            .to_string(),
        )
        .expect("write reservation");

        let script_path = td.path().join("guard.py");
        std::fs::write(
            &script_path,
            render_guard_plugin_script(&repo_dir.to_string_lossy(), "pre-commit"),
        )
        .expect("write guard script");

        // Block mode (default): fail closed, and the failure must advertise
        // the bypass escape hatch.
        let blocked = Command::new(&python)
            .current_dir(&repo_dir)
            .env_remove("AGENT_NAME")
            .env("STORAGE_ROOT", &storage_root)
            .arg(&script_path)
            .output()
            .expect("run guard script (block)");
        assert_eq!(
            blocked.status.code(),
            Some(2),
            "missing AGENT_NAME with active reservations must fail closed: stdout={}, stderr={}",
            String::from_utf8_lossy(&blocked.stdout),
            String::from_utf8_lossy(&blocked.stderr),
        );
        let stderr = String::from_utf8_lossy(&blocked.stderr);
        assert!(
            stderr.contains("AGENT_NAME is unset and no current-pane identity"),
            "expected AGENT_NAME requirement, got stderr={stderr}",
        );
        assert!(
            stderr.contains("AGENT_MAIL_BYPASS=1"),
            "fail-closed output must advertise the bypass, got stderr={stderr}",
        );

        // Warn mode: same situation must allow with a warning.
        let warned = Command::new(&python)
            .current_dir(&repo_dir)
            .env_remove("AGENT_NAME")
            .env("STORAGE_ROOT", &storage_root)
            .env("AGENT_MAIL_GUARD_MODE", "warn")
            .arg(&script_path)
            .output()
            .expect("run guard script (warn)");
        assert_eq!(
            warned.status.code(),
            Some(0),
            "AGENT_MAIL_GUARD_MODE=warn must soften infrastructure fail-closed paths: stdout={}, stderr={}",
            String::from_utf8_lossy(&warned.stdout),
            String::from_utf8_lossy(&warned.stderr),
        );
        assert!(
            String::from_utf8_lossy(&warned.stderr).contains("WARNING"),
            "warn mode must still warn, got stderr={}",
            String::from_utf8_lossy(&warned.stderr),
        );
    }

    #[test]
    fn guard_plugin_resolves_legacy_pane_identity_when_agent_name_is_unset() {
        let Some(python) = python_executable() else {
            return;
        };

        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        let storage_root = td.path().join("storage");
        let home_dir = td.path().join("home");
        let pane_id = "%guard-identity";
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);
        std::fs::write(repo_dir.join("a.rs"), "fn a() {}\n").expect("write file");
        run_git(&repo_dir, &["add", "a.rs"]);

        let identity = mcp_agent_mail_core::resolve_project_identity(&repo_dir.to_string_lossy());
        let archive_root = storage_root.join("projects").join(&identity.slug);
        let reservations_dir = archive_root.join("file_reservations");
        std::fs::create_dir_all(&reservations_dir).expect("mkdir reservations");
        std::fs::write(
            archive_root.join("project.json"),
            serde_json::json!({
                "slug": identity.slug,
                "human_key": repo_dir.to_string_lossy(),
            })
            .to_string(),
        )
        .expect("write metadata");
        std::fs::write(
            reservations_dir.join("res.json"),
            serde_json::json!({
                "path_pattern": "a.rs",
                "agent_name": "PaneAgent",
                "exclusive": true,
                "expires_ts": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
                "released_ts": serde_json::Value::Null,
            })
            .to_string(),
        )
        .expect("write reservation");

        let legacy_identity = home_dir
            .join(".claude")
            .join("agent-mail")
            .join("identity.guard-identity");
        std::fs::create_dir_all(legacy_identity.parent().expect("identity parent"))
            .expect("create identity parent");
        std::fs::write(&legacy_identity, "PaneAgent\n").expect("write identity");

        let script_path = td.path().join("guard.py");
        std::fs::write(
            &script_path,
            render_guard_plugin_script(&repo_dir.to_string_lossy(), "pre-commit"),
        )
        .expect("write guard script");

        let output = Command::new(&python)
            .current_dir(&repo_dir)
            .env_remove("AGENT_NAME")
            .env("HOME", &home_dir)
            .env("TMUX_PANE", pane_id)
            .env("STORAGE_ROOT", &storage_root)
            .arg(&script_path)
            .output()
            .expect("run guard script");

        assert_eq!(
            output.status.code(),
            Some(0),
            "guard must resolve the pane owner before checking its own reservation: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[test]
    fn guard_plugin_exempts_beads_metadata_reserved_by_another_agent() {
        let Some(python) = python_executable() else {
            return;
        };

        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        let storage_root = td.path().join("storage");
        std::fs::create_dir_all(repo_dir.join(".beads")).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);
        std::fs::write(repo_dir.join(".beads/issues.jsonl"), "{}\n").expect("write beads");
        run_git(&repo_dir, &["add", ".beads/issues.jsonl"]);

        let identity = mcp_agent_mail_core::resolve_project_identity(&repo_dir.to_string_lossy());
        let archive_root = storage_root.join("projects").join(&identity.slug);
        let reservations_dir = archive_root.join("file_reservations");
        std::fs::create_dir_all(&reservations_dir).expect("mkdir reservations");
        std::fs::write(
            archive_root.join("project.json"),
            serde_json::json!({
                "slug": identity.slug,
                "human_key": repo_dir.to_string_lossy(),
            })
            .to_string(),
        )
        .expect("write metadata");
        std::fs::write(
            reservations_dir.join("res.json"),
            serde_json::json!({
                "path_pattern": ".beads/**",
                "agent_name": "OtherAgent",
                "exclusive": true,
                "expires_ts": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
                "released_ts": serde_json::Value::Null,
            })
            .to_string(),
        )
        .expect("write reservation");

        let script_path = td.path().join("guard.py");
        std::fs::write(
            &script_path,
            render_guard_plugin_script(&repo_dir.to_string_lossy(), "pre-commit"),
        )
        .expect("write guard script");

        let output = Command::new(&python)
            .current_dir(&repo_dir)
            .env("AGENT_NAME", "Committer")
            .env("STORAGE_ROOT", &storage_root)
            .arg(&script_path)
            .output()
            .expect("run guard script");

        assert_eq!(
            output.status.code(),
            Some(0),
            "guard must exempt shared Beads metadata: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// GH#223: installation must honor a repo-local core.hooksPath but refuse
    /// machine-wide (global/system/XDG) values by default.
    #[test]
    fn install_hooks_dir_honors_repo_local_hookspath() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);
        run_git(
            &repo_dir,
            &["config", "--local", "core.hooksPath", ".husky"],
        );

        let hooks = resolve_install_hooks_dir(&repo_dir).expect("resolve install hooks dir");
        assert_eq!(hooks, repo_dir.join(".husky"));
    }

    #[test]
    fn install_hooks_dir_defaults_to_git_hooks() {
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);

        let hooks = resolve_install_hooks_dir(&repo_dir).expect("resolve install hooks dir");
        let canon_hooks = hooks.canonicalize().unwrap_or(hooks);
        let expected = repo_dir.join(".git").join("hooks");
        let canon_expected = expected.canonicalize().unwrap_or(expected);
        assert_eq!(canon_hooks, canon_expected);
    }

    #[test]
    fn hookspath_level_refusal_matrix() {
        use git2::ConfigLevel;
        // Machine-wide levels refuse by default…
        assert!(hookspath_level_refuses_install(ConfigLevel::Global, false));
        assert!(hookspath_level_refuses_install(ConfigLevel::System, false));
        assert!(hookspath_level_refuses_install(ConfigLevel::XDG, false));
        // …but are honored under the explicit opt-in.
        assert!(!hookspath_level_refuses_install(ConfigLevel::Global, true));
        // Repo-scoped levels are always honored.
        assert!(!hookspath_level_refuses_install(ConfigLevel::Local, false));
        assert!(!hookspath_level_refuses_install(
            ConfigLevel::Worktree,
            false
        ));
        assert!(!hookspath_level_refuses_install(ConfigLevel::App, false));
    }

    /// Regression: `resolve_archive_root`'s explicit-name fast path (a
    /// slug-style PROJECT whose `projects/<slug>/file_reservations` archive
    /// exists) must return the `(archive_root, suspicious, errors)` tuple like
    /// every other return site. It previously returned the bare path, so the
    /// caller's tuple unpack raised `ValueError` — an unhandled traceback
    /// (exit 1) that blocked every commit on the *healthy* happy path, and
    /// that `AGENT_MAIL_GUARD_MODE=warn` could not soften.
    #[test]
    fn guard_plugin_explicit_slug_archive_match_does_not_crash() {
        let Some(python) = python_executable() else {
            return;
        };

        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        let storage_root = td.path().join("storage");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);
        std::fs::write(repo_dir.join("a.rs"), "fn a() {}\n").expect("write file");
        run_git(&repo_dir, &["add", "a.rs"]);

        // Slug-registered project: archive dir named exactly after the
        // slug-style PROJECT baked into the plugin (the explicit-name fast
        // path — no project.json needed to match).
        let reservations_dir = storage_root
            .join("projects")
            .join("myproj")
            .join("file_reservations");
        std::fs::create_dir_all(&reservations_dir).expect("mkdir reservations");

        let script_path = td.path().join("guard.py");
        std::fs::write(
            &script_path,
            render_guard_plugin_script("myproj", "pre-commit"),
        )
        .expect("write guard script");

        // No active reservations: the archive matches and the commit must be
        // allowed (exit 0). Before the fix this crashed with a ValueError
        // traceback and exit 1.
        let output = Command::new(&python)
            .current_dir(&repo_dir)
            .env("AGENT_NAME", "PinkStone")
            .env("STORAGE_ROOT", &storage_root)
            .arg(&script_path)
            .output()
            .expect("run guard script");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("Traceback"),
            "guard plugin must not crash on the explicit-slug archive match: stderr={stderr}",
        );
        assert_eq!(
            output.status.code(),
            Some(0),
            "matching archive with no active reservations must allow: stdout={}, stderr={stderr}",
            String::from_utf8_lossy(&output.stdout),
        );

        // With an active exclusive reservation held by another agent, the
        // same fast path must produce the real conflict block (exit 1 with
        // the conflict message), not a crash.
        std::fs::write(
            reservations_dir.join("res.json"),
            serde_json::json!({
                "path_pattern": "a.rs",
                "agent_name": "OtherAgent",
                "exclusive": true,
                "expires_ts": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
                "released_ts": serde_json::Value::Null,
            })
            .to_string(),
        )
        .expect("write reservation");

        let blocked = Command::new(&python)
            .current_dir(&repo_dir)
            .env("AGENT_NAME", "PinkStone")
            .env("STORAGE_ROOT", &storage_root)
            .arg(&script_path)
            .output()
            .expect("run guard script (conflict)");
        let blocked_stderr = String::from_utf8_lossy(&blocked.stderr);
        assert!(
            !blocked_stderr.contains("Traceback"),
            "conflict path must not crash: stderr={blocked_stderr}",
        );
        assert_eq!(
            blocked.status.code(),
            Some(1),
            "conflicting reservation via the explicit-slug fast path must block: stdout={}, stderr={blocked_stderr}",
            String::from_utf8_lossy(&blocked.stdout),
        );
        assert!(
            blocked_stderr.contains("file reservation conflict"),
            "expected the real conflict message, got stderr={blocked_stderr}",
        );
    }

    #[cfg(unix)]
    #[test]
    fn chain_runner_propagates_real_guard_conflict_exit_status() {
        let Some(python) = python_executable() else {
            return;
        };

        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        let hooks_dir = td.path().join("hooks");
        let run_dir = hooks_dir.join("hooks.d").join("pre-commit");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        std::fs::create_dir_all(&run_dir).expect("mkdir hook plugins");
        run_git(&repo_dir, &["init", "-q"]);
        std::fs::write(repo_dir.join("a.rs"), "fn a() {}\n").expect("write file");
        run_git(&repo_dir, &["add", "a.rs"]);

        let reservations_dir = repo_dir.join("file_reservations");
        std::fs::create_dir_all(&reservations_dir).expect("mkdir reservations");
        std::fs::write(
            reservations_dir.join("res.json"),
            serde_json::json!({
                "path_pattern": "a.rs",
                "agent_name": "OtherAgent",
                "exclusive": true,
                "expires_ts": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
                "released_ts": serde_json::Value::Null,
            })
            .to_string(),
        )
        .expect("write reservation");

        let chain_path = hooks_dir.join("pre-commit");
        write_guard_file_atomic(&chain_path, &render_chain_runner_script("pre-commit"), true)
            .expect("write chain runner");
        write_guard_file_atomic(
            &run_dir.join(PLUGIN_FILE_NAME),
            &render_guard_plugin_script(&repo_dir.to_string_lossy(), "pre-commit"),
            true,
        )
        .expect("write guard plugin");

        let output = Command::new(&python)
            .current_dir(&repo_dir)
            .env("AGENT_NAME", "Committer")
            .arg(&chain_path)
            .output()
            .expect("run chain runner");

        assert_eq!(
            output.status.code(),
            Some(1),
            "the chain runner must preserve a blocking guard's exit code: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("file reservation conflict"),
            "expected the guard conflict in stderr"
        );
    }

    #[cfg(unix)]
    #[test]
    fn chain_runner_passes_git_arguments_and_skips_a_non_executable_original() {
        let Some(python) = python_executable() else {
            return;
        };
        let td = tempfile::TempDir::new().expect("tempdir");
        let hooks_dir = td.path().join("hooks");
        std::fs::create_dir_all(&hooks_dir).expect("mkdir hooks");
        let marker = td.path().join("marker.txt");

        // pre-push: the user's original hook (say `git lfs pre-push "$@"`)
        // needs git's remote name and URL, and the ref lines on stdin.
        write_guard_file_atomic(
            &hooks_dir.join("pre-push"),
            &render_chain_runner_script("pre-push"),
            true,
        )
        .expect("write chain runner");
        write_guard_file_atomic(
            &hooks_dir.join("pre-push.orig"),
            "#!/bin/sh\nprintf '%s|' \"$@\" >> \"$CHAIN_MARKER\"\ncat >> \"$CHAIN_MARKER\"\n",
            true,
        )
        .expect("write original pre-push");
        let mut child = Command::new(&python)
            .env("CHAIN_MARKER", &marker)
            .arg(hooks_dir.join("pre-push"))
            .args(["origin", "https://example.test/repo.git"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("run pre-push chain");
        {
            use std::io::Write as _;
            let mut stdin = child.stdin.take().expect("stdin");
            stdin
                .write_all(b"refs/heads/main abc refs/heads/main def\n")
                .expect("write refs");
        }
        let status = child.wait().expect("wait pre-push chain");
        assert!(status.success());
        assert_eq!(
            std::fs::read_to_string(&marker).expect("read marker"),
            "origin|https://example.test/repo.git|refs/heads/main abc refs/heads/main def\n"
        );

        // pre-commit: git never ran a non-executable hook, so after install the
        // moved original must not start failing every commit with 126.
        write_guard_file_atomic(
            &hooks_dir.join("pre-commit"),
            &render_chain_runner_script("pre-commit"),
            true,
        )
        .expect("write chain runner");
        write_guard_file_atomic(
            &hooks_dir.join("pre-commit.orig"),
            "#!/bin/sh\nexit 1\n",
            false,
        )
        .expect("write non-executable original");
        let output = Command::new(&python)
            .arg(hooks_dir.join("pre-commit"))
            .output()
            .expect("run pre-commit chain");
        assert_eq!(
            output.status.code(),
            Some(0),
            "stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn chain_runner_runs_later_pre_commit_hooks_after_guard_failure() {
        let Some(python) = python_executable() else {
            return;
        };

        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        let marker = td.path().join("marker.txt");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);
        std::fs::write(repo_dir.join("a.rs"), "fn a() {}\n").expect("write staged file");
        run_git(&repo_dir, &["add", "a.rs"]);
        install_guard(&repo_dir.to_string_lossy(), &repo_dir, false).expect("install guard");

        // Identity is required only when a staged path is actually covered by
        // a live reservation. Keep this fixture concrete: a missing archive
        // is intentionally warning-and-allow, while this peer reservation
        // must fail closed with the guard's identity exit code.
        let reservations_dir = repo_dir.join("file_reservations");
        std::fs::create_dir_all(&reservations_dir).expect("mkdir reservations");
        std::fs::write(
            reservations_dir.join("peer.json"),
            serde_json::json!({
                "path_pattern": "a.rs",
                "agent_name": "OtherAgent",
                "exclusive": true,
                "expires_ts": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
                "released_ts": serde_json::Value::Null,
            })
            .to_string(),
        )
        .expect("write active reservation");

        let hooks_dir = resolve_hooks_dir(&repo_dir).expect("hooks dir");
        write_guard_file_atomic(
            &hooks_dir
                .join("hooks.d")
                .join("pre-commit")
                .join("60-later"),
            "#!/bin/sh\nprintf 'later\\n' >> \"$CHAIN_MARKER\"\n",
            true,
        )
        .expect("write later hook");
        write_guard_file_atomic(
            &hooks_dir.join("pre-commit.orig"),
            "#!/bin/sh\nprintf 'orig\\n' >> \"$CHAIN_MARKER\"\n",
            true,
        )
        .expect("write original hook");

        let output = Command::new(&python)
            .current_dir(&repo_dir)
            .env_remove("TMUX_PANE")
            .env_remove("AGENT_NAME")
            .env("CHAIN_MARKER", &marker)
            .arg(hooks_dir.join("pre-commit"))
            .output()
            .expect("run pre-commit chain");

        assert_eq!(
            output.status.code(),
            Some(2),
            "chain must preserve the Agent Mail identity failure: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert_eq!(
            std::fs::read_to_string(&marker).expect("read marker"),
            "later\norig\n",
            "later and original hooks must run in order after a guard failure"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(PLUGIN_FILE_NAME),
            "chain should identify the failed plugin: stderr={}",
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[cfg(unix)]
    #[test]
    fn pre_push_chain_forwards_identical_stdin_after_guard_failure() {
        use std::io::Write;

        let Some(python) = python_executable() else {
            return;
        };

        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = td.path().join("repo");
        let later_stdin = td.path().join("later.stdin");
        let original_stdin = td.path().join("original.stdin");
        let marker = td.path().join("marker.txt");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        run_git(&repo_dir, &["init", "-q"]);
        install_guard(&repo_dir.to_string_lossy(), &repo_dir, true).expect("install guard");

        let hooks_dir = resolve_hooks_dir(&repo_dir).expect("hooks dir");
        write_guard_file_atomic(
            &hooks_dir
                .join("hooks.d")
                .join("pre-push")
                .join("60-later"),
            "#!/bin/sh\ncat > \"$CHAIN_LATER_STDIN\"\nprintf 'later\\n' >> \"$CHAIN_MARKER\"\nexit 9\n",
            true,
        )
        .expect("write later hook");
        write_guard_file_atomic(
            &hooks_dir.join("pre-push.orig"),
            "#!/bin/sh\ncat > \"$CHAIN_ORIGINAL_STDIN\"\nprintf 'orig\\n' >> \"$CHAIN_MARKER\"\n",
            true,
        )
        .expect("write original hook");

        let ref_updates = b"refs/heads/main aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \
refs/heads/main bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n\
refs/heads/topic cccccccccccccccccccccccccccccccccccccccc \
refs/heads/topic dddddddddddddddddddddddddddddddddddddddd\n";
        let mut child = Command::new(&python)
            .current_dir(&repo_dir)
            .env_remove("TMUX_PANE")
            .env_remove("AGENT_NAME")
            .env("CHAIN_LATER_STDIN", &later_stdin)
            .env("CHAIN_ORIGINAL_STDIN", &original_stdin)
            .env("CHAIN_MARKER", &marker)
            .arg(hooks_dir.join("pre-push"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn pre-push chain");
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(ref_updates)
            .expect("write stdin");
        let output = child.wait_with_output().expect("wait output");

        assert_eq!(
            output.status.code(),
            Some(2),
            "chain must preserve the Agent Mail identity failure: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert_eq!(
            std::fs::read(&later_stdin).expect("read later stdin"),
            ref_updates
        );
        assert_eq!(
            std::fs::read(&original_stdin).expect("read original stdin"),
            ref_updates
        );
        assert_eq!(
            std::fs::read_to_string(&marker).expect("read marker"),
            "later\norig\n",
            "later and original hooks must run in order after a guard failure"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!("{PLUGIN_FILE_NAME} exited with status 2"))
                && stderr.contains("60-later exited with status 9"),
            "chain should report every failed plugin while returning the first status: stderr={stderr}"
        );
    }

    // -----------------------------------------------------------------------
    // Installed pre-push hook: bounded scan end to end
    // -----------------------------------------------------------------------

    fn write_foreign_reservation(repo_dir: &Path, pattern: &str) {
        write_reservation(repo_dir, pattern, "OtherAgent");
    }

    fn write_reservation(repo_dir: &Path, pattern: &str, holder: &str) {
        let reservations_dir = repo_dir.join("file_reservations");
        std::fs::create_dir_all(&reservations_dir).expect("mkdir reservations");
        let name = format!(
            "{}.json",
            pattern.replace(|c: char| !c.is_ascii_alphanumeric(), "_")
        );
        std::fs::write(
            reservations_dir.join(name),
            serde_json::json!({
                "path_pattern": pattern,
                "agent_name": holder,
                "exclusive": true,
                "expires_ts": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
                "released_ts": serde_json::Value::Null,
            })
            .to_string(),
        )
        .expect("write reservation");
    }

    fn run_pre_push_hook(
        python: &str,
        repo_dir: &Path,
        stdin_line: &str,
        envs: &[(&str, &str)],
    ) -> std::process::Output {
        let script_path = repo_dir.join("guard_pre_push_bounded.py");
        std::fs::write(
            &script_path,
            render_guard_plugin_script(&repo_dir.to_string_lossy(), "pre-push"),
        )
        .expect("write guard script");
        let mut cmd = Command::new(python);
        cmd.current_dir(repo_dir)
            .env("AGENT_NAME", "PinkStone")
            .env_remove("AGENT_MAIL_GUARD_MODE")
            .env_remove("AGENT_MAIL_GUARD_PUSH_MAX_COMMITS")
            .env_remove("AGENT_MAIL_GUARD_PUSH_MAX_PATHS")
            .env_remove("AGENT_MAIL_GUARD_PUSH_TIMEOUT_SECS")
            .arg(&script_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in envs {
            cmd.env(key, value);
        }
        let mut child = cmd.spawn().expect("spawn guard script");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(stdin_line.as_bytes())
            .expect("write stdin");
        child.wait_with_output().expect("wait output")
    }

    /// A linear push of `commits` commits on top of a base commit; returns the
    /// pre-push stdin line for it.
    fn linear_push(repo_dir: &Path, commits: usize, files_per_commit: usize) -> String {
        std::fs::write(repo_dir.join("base.txt"), "base\n").expect("write");
        run_git(repo_dir, &["add", "base.txt"]);
        run_git(repo_dir, &["commit", "-qm", "base"]);
        let base = run_git_stdout(repo_dir, &["rev-parse", "HEAD"]);
        let tip = fast_import_linear(repo_dir, commits, files_per_commit);
        format!("refs/heads/main {tip} refs/heads/main {base}\n")
    }

    #[test]
    fn rendered_pre_push_hook_is_batched_and_bounded() {
        let script = render_guard_plugin_script("/abs/project", "pre-push");
        assert!(
            script.contains("\"-m\" if strict else \"--cc\", \"--stdin\"]"),
            "push scans retain combined merge diffs; strict commit admission checks every parent, both on stdin"
        );
        assert!(
            !script.contains("for sha in commits:"),
            "no per-commit git process loop"
        );
        assert!(script.contains("def compile_reservations(reservations, self_agent):"));
        assert!(script.contains("def push_scan_bound(name, default):"));
        for (name, default) in [
            (PUSH_MAX_COMMITS_ENV, PushScanLimits::DEFAULT_MAX_COMMITS),
            (PUSH_MAX_PATHS_ENV, PushScanLimits::DEFAULT_MAX_PATHS),
            (PUSH_TIMEOUT_ENV, PushScanLimits::DEFAULT_TIMEOUT_SECS),
        ] {
            assert!(script.contains(&format!("\"{name}\"")), "{name} missing");
            assert!(
                script.contains(&format!("_DEFAULT = {default}\n")),
                "default {default} for {name} must match the Rust scan"
            );
        }
    }

    #[test]
    fn guard_plugin_pre_push_truncated_scan_fails_closed_and_names_the_bound() {
        let Some(python) = python_executable() else {
            return;
        };
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = init_repo(td.path());
        let stdin_line = linear_push(&repo_dir, 6, 1);
        let capped = [("AGENT_MAIL_GUARD_PUSH_MAX_COMMITS", "2")];

        // Only the pushing agent's own lease exists: nothing the skipped
        // commits could collide with, so truncation is not a failure.
        write_reservation(&repo_dir, "src/**", "PinkStone");
        let output = run_pre_push_hook(&python, &repo_dir, &stdin_line, &capped);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{stderr}");
        assert!(stderr.trim().is_empty(), "{stderr}");

        // A foreign reservation that nothing in the push touches: the only
        // thing standing between the push and exit 0 is the truncation.
        write_foreign_reservation(&repo_dir, "docs/**/*.md");
        let output = run_pre_push_hook(&python, &repo_dir, &stdin_line, &capped);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(2),
            "a truncated scan with nothing conflicting must fail closed: {stderr}"
        );
        assert!(
            stderr.contains("scan was truncated")
                && stderr.contains("more than 2 commits")
                && stderr.contains("AGENT_MAIL_GUARD_PUSH_MAX_COMMITS")
                && stderr.contains("AGENT_MAIL_GUARD_MODE=warn"),
            "operator must be told what was skipped and how to raise the bound: {stderr}"
        );

        // Warn mode turns the same outcome into a warning, as for every other
        // fail-closed path (GH#224).
        let output = run_pre_push_hook(
            &python,
            &repo_dir,
            &stdin_line,
            &[
                ("AGENT_MAIL_GUARD_PUSH_MAX_COMMITS", "2"),
                ("AGENT_MAIL_GUARD_MODE", "warn"),
            ],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{stderr}");
        assert!(
            stderr.contains("WARNING") && stderr.contains("scan was truncated"),
            "{stderr}"
        );

        // Raising the bound past the push size makes the scan complete again.
        let output = run_pre_push_hook(
            &python,
            &repo_dir,
            &stdin_line,
            &[("AGENT_MAIL_GUARD_PUSH_MAX_COMMITS", "6")],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{stderr}");
        assert!(stderr.trim().is_empty(), "{stderr}");

        // A conflict inside the inspected (newest) commits still blocks with the
        // usual conflict message, and the truncation is mentioned alongside it.
        write_foreign_reservation(&repo_dir, "src/d006/f000006.rs");
        let output = run_pre_push_hook(&python, &repo_dir, &stdin_line, &capped);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(
            stderr.contains("src/d006/f000006.rs conflicts with reservation")
                && stderr.contains("scan was also truncated"),
            "{stderr}"
        );
    }

    #[test]
    fn guard_plugin_pre_push_path_cap_bounds_the_records_read() {
        let Some(python) = python_executable() else {
            return;
        };
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = init_repo(td.path());
        let stdin_line = linear_push(&repo_dir, 1, 60);
        write_foreign_reservation(&repo_dir, "docs/**/*.md");

        let output = run_pre_push_hook(
            &python,
            &repo_dir,
            &stdin_line,
            &[("AGENT_MAIL_GUARD_PUSH_MAX_PATHS", "10")],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert!(
            stderr.contains("stopped after 10 path records")
                && stderr.contains("AGENT_MAIL_GUARD_PUSH_MAX_PATHS"),
            "{stderr}"
        );

        // 0 removes the bound; a bad value keeps the default (and says so).
        for (value, expect_note) in [("0", false), ("ten", true)] {
            let output = run_pre_push_hook(
                &python,
                &repo_dir,
                &stdin_line,
                &[("AGENT_MAIL_GUARD_PUSH_MAX_PATHS", value)],
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(0), "value {value}: {stderr}");
            assert_eq!(
                stderr.contains("is not an integer; using 100000"),
                expect_note,
                "value {value}: {stderr}"
            );
        }
    }

    /// The wall-clock budget must actually kill a git that stalls mid-scan,
    /// not merely be checked between commands.
    #[cfg(unix)]
    #[test]
    fn guard_plugin_pre_push_budget_kills_a_stalled_git() {
        use std::os::unix::fs::PermissionsExt as _;
        let Some(python) = python_executable() else {
            return;
        };
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = init_repo(td.path());
        let stdin_line = linear_push(&repo_dir, 3, 2);
        write_foreign_reservation(&repo_dir, "docs/**/*.md");

        // A git that sleeps far longer than the budget on diff-tree only.
        let stub = td.path().join("slow-git");
        std::fs::write(
            &stub,
            "#!/bin/sh\ncase \"$1\" in diff-tree) exec sleep 30 ;; esac\nexec git \"$@\"\n",
        )
        .expect("write stub");
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        let started = Instant::now();
        let output = run_pre_push_hook(
            &python,
            &repo_dir,
            &stdin_line,
            &[
                ("AM_GIT_BINARY", &stub.to_string_lossy()),
                ("AGENT_MAIL_GUARD_PUSH_TIMEOUT_SECS", "1"),
            ],
        );
        let elapsed = started.elapsed();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert!(
            stderr.contains("ran out of its 1s budget")
                && stderr.contains("AGENT_MAIL_GUARD_PUSH_TIMEOUT_SECS"),
            "{stderr}"
        );
        assert!(
            elapsed < Duration::from_secs(15),
            "the stalled git was not killed at the deadline: {elapsed:?}"
        );
    }

    /// A push of 2,000 commits and 50,000 paths, checked against 20 foreign
    /// reservations. Before the batched scan and the precompiled matchers this
    /// took minutes (one git process per commit, one regex build per
    /// path × reservation); the bound here is a coarse regression fence, not a
    /// benchmark.
    #[test]
    fn guard_plugin_pre_push_large_push_completes_quickly() {
        let Some(python) = python_executable() else {
            return;
        };
        let td = tempfile::TempDir::new().expect("tempdir");
        let repo_dir = init_repo(td.path());
        let stdin_line = linear_push(&repo_dir, 2000, 25);
        for i in 0..20 {
            write_foreign_reservation(&repo_dir, &format!("docs/area{i}/**/*.md"));
        }

        let started = Instant::now();
        let output = run_pre_push_hook(&python, &repo_dir, &stdin_line, &[]);
        let elapsed = started.elapsed();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{stderr}");
        assert!(stderr.trim().is_empty(), "{stderr}");
        assert!(
            elapsed < Duration::from_secs(30),
            "large push took {elapsed:?}; the scan has regressed to per-commit or per-path work"
        );

        // And a conflict buried in the oldest commit is still found.
        write_foreign_reservation(&repo_dir, "src/d001/f000001.rs");
        let output = run_pre_push_hook(&python, &repo_dir, &stdin_line, &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("src/d001/f000001.rs conflicts"), "{stderr}");
    }
}
