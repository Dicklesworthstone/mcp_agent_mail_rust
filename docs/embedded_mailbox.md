# Embedded mailbox

`mcp_agent_mail_storage::mailbox::Mailbox` exposes authenticated mail and file
reservations to a Rust host without starting an MCP server. The host supplies its
Asupersync `Cx`, an explicit `Config`, and a `DbPool`. The configured SQLite file
and archive root must match the injected pool; the mailbox requires a writable,
file-backed database. Opening a handle also verifies the caller's existing,
active registration.

The host owns runtime scheduling, identity registration, configuration, and
recovery scheduling. Use `MessageSenderProof::Token(AgentCredentialProof { .. })`
for a registration credential. `MessageSenderProof::Session` is for a session
the host has already authenticated; its identity fields are not credentials an
untrusted caller can assert. Operations recheck live authority, so an open handle
does not bypass token rotation, retirement, or deregistration.

## Use the same runtime in an external Cargo workspace

Cargo reads `[patch.crates-io]` from the consumer's workspace root. Adding
`mcp-agent-mail-storage` as a path dependency alone can select a second
Asupersync 0.5.0 from the registry. Its `Cx` has a different Rust type from
the one in the pinned Git revision. The same resolution can replace the
patched SQLite engine and SQLModel connection pool with registry packages.

From the Agent Mail checkout, run the following command with Python 3.11+
and the pinned Rust toolchain. It prints the directory containing independent
Cargo projects, lockfiles, dependency trees and a JSON report.

```bash
python3 scripts/check_embedded_consumer.py
```

1. Choose `storage-default` or `storage-portable` for a host that only embeds
   the mailbox. The `server-*` examples depend on the server. The `union-*`
   examples import both libraries. The combined example enables default
   and portable features together.
2. Use the example's `[dependencies]` entries and merge **all five**
   `[patch.crates-io]` entries into the host workspace root. Keep any
   additional direct mail dependencies on the same checkout. Take the
   manifest and lockfile from the same revision.
3. For a new host, start with the example's lockfile. For an existing host,
   preserve its lockfile, reconcile conflicting pins and review the resolved
   changes. Check `cargo tree --locked -e normal,build -i asupersync` from
   the host. The host, storage and database must resolve the same Git
   package. Keep the three SQLModel patches together and check the
   `fsqlite-core` revision against the example before shipping.

The checker seeds each fresh lock from Agent Mail's `Cargo.lock`, then
resolves it from the host directory for all six release targets. Use
`--offline` with a populated cache, `--shallow` for Cargo's shallow Git cache,
and repeat `--target TRIPLE` to select a subset of the targets.
The `unpatched` directory is a negative control.
It must expose two distinct runtime sources. A passing report covers Cargo
resolution only. Compile and exercise the host separately.

## Send with an injected store

This function uses the public API and returns both the committed receipt and
the archive status to its caller. It constructs no runtime and reads no global
configuration. The sender and recipient must already belong to `project_id`.

```rust
use asupersync::{Cx, Outcome};
use mcp_agent_mail_core::Config;
use mcp_agent_mail_db::{DbPool, MessageRow};
use mcp_agent_mail_db::idempotency::IdempotentOutcome;
use mcp_agent_mail_db::queries::{AgentCredentialProof, MessageSenderProof};
use mcp_agent_mail_storage::mailbox::{
    Mailbox, MailboxError, Published, Recipient, RecipientKind, SendRequest,
};

pub async fn send_build_result(
    cx: &Cx,
    config: &Config,
    pool: &DbPool,
    project_id: i64,
    sender_id: i64,
    sender_name: &str,
    registration_token: &str,
    recipient_id: i64,
) -> Outcome<Published<IdempotentOutcome<MessageRow>>, MailboxError> {
    let proof = MessageSenderProof::Token(AgentCredentialProof {
        project_id,
        agent_name: sender_name,
        registration_token,
    });
    let mailbox = match Mailbox::open(
        cx, config, pool, project_id, sender_id, proof,
    ).await {
        Outcome::Ok(mailbox) => mailbox,
        Outcome::Err(error) => return Outcome::Err(error),
        Outcome::Cancelled(reason) => return Outcome::Cancelled(reason),
        Outcome::Panicked(payload) => return Outcome::Panicked(payload),
    };
    let recipients = [Recipient {
        agent_id: recipient_id,
        kind: RecipientKind::To,
    }];
    let request = SendRequest {
        subject: "Build 42 completed",
        body_md: "The build succeeded. Review the generated artifacts.",
        recipients: &recipients,
        thread_id: Some("build-42"),
        topic: Some("build"),
        importance: "normal",
        ack_required: true,
        idempotency_key: Some("build-42-result"),
    };
    mailbox.send(cx, &request).await
}
```

Reuse the same key and request when retrying this logical send. Choose a new key
for another build. Keys are isolated by actor and operation. A reused key with
a different request returns `IdempotentOutcome::Conflict`; it does not send a
second message. Fingerprints use stable project and agent identities so ordinary
database ID remapping does not change request identity.

## Supply the host clock

Bind a clock to a dedicated pool before opening the actors. This example
uses an atomic timestamp so a simulation can advance time without sleeping.

```rust
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use mcp_agent_mail_db::DbPool;
use mcp_agent_mail_storage::mailbox::MailboxClock;

fn simulation_pool(pool: DbPool, time: Arc<AtomicI64>) -> (DbPool, MailboxClock) {
    let clock = MailboxClock::new(move || Some(time.load(Ordering::Acquire)));
    (pool.with_mailbox_clock(clock.clone()), clock)
}
```

Pass the returned pool to `Mailbox::open`. Clones share the clock. Separate
stores can advance independently. Use one timeline for the entire database,
including all writers and maintenance, since a keyed transaction prunes
expired claims across the store. Never mix a simulated timeline and a service
writer on one database. Unconfigured pools retain the service clock.

The callback returns positive UTC Unix microseconds as `i64`, or `None` when
time is unavailable. It runs inside transactions and archive locks, so it
must be fast, nonblocking and free of mailbox calls. Equal samples are valid.
A regression below the largest observed sample, unavailable time or a date
outside the archive range (through year 9999) fails the operation with
`mailbox_clock`. An invalid sample after commit can defer publication.
The high-water mark belongs to the clock instance. The host must durably
advance its timeline and restore it before reopening, returning `None` if it
cannot establish continuity. The library cannot detect a host resetting
time across processes. Runtime deadlines, cancellation, Git commit times
and retry backoff continue to use their normal clocks.

Each admitted write attempt samples time again. Messages, first read and
ACK receipts, leases, releases and retry records store integer microseconds.
Archive timestamps use UTC with microsecond precision. A one-second lease
created at `t` is inactive at `t + 1_000_000`. Reacquiring an active lease
keeps the original creation time and the later of the current expiry and
the new deadline. Publication rechecks the current owner, release and
expiry after acquiring its locks. A retained key replays the historical
receipt even if another actor now owns the path. On a clock-bound handle,
`release` skips expired grants, including grants that expire while waiting
for the write transaction.

Retry retention is separate from the lease TTL. The default is 86,400 seconds
(`AM_IDEMPOTENCY_RETENTION_SECS`). A key remains eligible **through** its
stored `expires_ts`, and becomes fresh one microsecond later. Replaying or
reopening never resets that deadline. For offline readable-source recovery,
pass the same clock to
`mcp_agent_mail_db::reconstruct::reconstruct_from_archive_with_private_salvage_and_clock`.
It applies the host cutoff at the source snapshot and preserves original
deadlines. Archive-only recovery has no retry claims.

## Operations and scope

| Method | Behavior |
| --- | --- |
| `send(cx, &SendRequest)` | Same-project delivery to explicit `To`, `Cc`, or `Bcc` agent IDs; Markdown body, optional thread label/topic, importance, ACK request, and optional retry key. |
| `reply(cx, parent_id, &SendRequest)` | Replies to one exact visible message, inherits its thread, and durably records its immediate parent. Omit the requested thread to inherit it; an explicit thread must match. Retry keys are separate from sends. |
| `inbox(cx, since_ts, limit, include_bodies)` | Non-consuming private inbox read; it does not mark mail read or acknowledged. |
| `mark_read(cx, message_id)` | Marks the caller's eligible delivery read, preserving the first read timestamp and leaving acknowledgement state unchanged. |
| `thread(cx, thread_id, limit)` | Returns only messages visible to the caller. Visibility is applied before the limit; non-senders do not receive BCC lists. |
| `acknowledge(cx, message_id, key)` | Acknowledges the caller's eligible delivery using the atomic receipt engine. |
| `reserve(cx, &ReservationRequest)` | Acquires or renews relative path patterns with overlap checks, a TTL of 1–86400 seconds, exclusive/shared intent, reason, and optional retry key. |
| `release(cx, paths, ids)` | Releases the caller's selected leases. `None, None` releases all of that caller's leases; explicitly empty filters are rejected. |
| `repair(cx, &mut cursor, &stop)` | Runs agent-lifecycle, message, active-reservation, terminal-release, and receipt/contact/product recovery for the injected store, with separate bounded progress reports. |

Replies take explicit recipients, subject, body, topic, importance, and ACK
intent. Only thread assignment is inherited: an unthreaded parent starts a
numeric thread using its own ID. The write transaction checks the exact parent's
visibility, including eligible shared-mailbox delivery; seeing another message
in the same thread does not authorize replying to a hidden parent. Same-key
replays retain their original message and lineage even if the parent is later
rethreaded or no longer visible, while current caller authority is still required.

This facade does not register agents, broadcast, resolve cross-project names,
or process attachments. Ordinary sends with a thread label do not establish
reply lineage. Their numeric thread labels must already be explicitly stored
and visible to the caller. Inbox and thread limits are at most
1000. A conflicting exclusive lease returns `DbError::ResourceBusy`. Check
both the returned grants and their publication status before starting work.

## Interpret both result layers

`mark_read` returns the delivery's first read timestamp. It never sets `ack_ts`:
reading a request and acknowledging it are separate operations. Repeating a read
preserves that timestamp without needing an idempotency key, and still rechecks
the current credential and active lifecycle. A receipt-sidecar error can follow
the database commit; retry `mark_read` for the same message to finish publication.

`send`, `reply`, and `reserve` return `Published<IdempotentOutcome<_>>`; `release` returns
`Published<Vec<FileReservationRow>>`. `Fresh` and `Replayed` describe the database
receipt. A replay preserves the original result and does not renew or reacquire
a historical reservation. Inspect `Published::archive` separately:

| Archive status | Meaning |
| --- | --- |
| `Published` | Required message/reservation artifacts passed native checks and Git HEAD verification. Profile commits use the existing commit coalescer. |
| `Deferred { reason }` | The database result committed, but archive or guard coverage is unproven. Retain the receipt and retry key, schedule repair, and do not report a durable file grant yet. |
| `NotRequired` | This result requires no active publication, for example an idempotency conflict, empty release, or released/expired reservation replay. It does not certify that the store has no other recovery work. |

Fresh and replayed reservations publish from current database authority under
the native archive locks, not from the saved grant payload. A concurrent release
or renewal therefore cannot be overwritten by replaying that historical receipt.
Message retries likewise reread authoritative routing and metadata before repair.

`Outcome::Err`, `Cancelled`, and `Panicked` remain distinct. Cancellation is
cooperative; filesystem/Git work is synchronous and is not a hard I/O deadline.
An ACK sidecar error can occur after its database commit: keep the same ACK key
when retrying, even though `acknowledge` does not return `Published`.

## Restart and recovery

Keep a `MailboxRecoveryCursor` and call `repair` during normal operation and
after restart. `MailboxRecoveryCursor::settled_before(started_at_micros)` lets
the message engine prioritize rows predating the host's startup. Inspect all
five fields of `MailboxRecoveryReport`; one successful pass does not prove the
backlog is empty. These scans cover the injected store, not only the handle's
caller. The facade starts no recovery service; repair starts the shared Git
commit workers when this store has pending recovery publication.

The `recovery_state` lane finishes committed read/ACK, contact and product
snapshots whose foreground archive publication failed, including work left by
an earlier process. It retires at most 32 outbox snapshots per pass, honors the
caller's cancellation and stop flag, and retains work while the state lock is
busy or disk pressure is critical. Files are sealed before the corresponding
database outbox versions are retired. Hosts can repair a committed ACK without
asking the caller to repeat it; the original timestamps remain intact.
`recovery_state.published` counts outbox snapshots whose recovery publication
was confirmed before retiring their exact database versions. Git publication
runs through the shared coalescer, including previously sealed work on a quiet
restart. A host needing to confirm Git durability before exit can call
`flush_async_commits_with_timeout` and require `AsyncCommitFlushStatus::Drained`.

Readable-source database salvage retains authenticated send, reply, reservation,
and versioned ACK claims. It proves the caller's project, identity and
incarnation before remapping actor-key prefixes and saved row IDs, and preserves
opaque fingerprints and historical results. Reply claims also require the same
immediate parent ID and immutable parent identity: a numeric parent remap is
refused because its opaque request fingerprint cannot safely be retargeted.
An ACK claim requires the same immutable message, exact direct or shared
delivery, and original read and ACK timestamps. Its numeric message ID must
remain unchanged because the request fingerprint includes that ID. Malformed
evidence or claim collisions refuse reconstruction.

Earlier ACK claims stored only a timestamp tuple. They remain replayable in
the original database, but an unexpired tuple refuses reconstruction because
it cannot identify the acknowledged message. Expired claims need no recovery.
Canonical Git archives do **not** contain these idempotency claims: archive-only
reconstruction does not restore their retry protection. Claims have finite
retention, so callers must not assume a key prevents duplicates forever.

## Advisory vs. host-enforced leases

Ordinary MCP/CLI clients and standalone `Mailbox` handles operate in
`LeaseEnforcementMode::AdvisoryOnly` (reported by `Mailbox::enforcement_mode()`).
Cooperative reservations detect overlapping claims in the database and archive,
but a display name, cooperative Git hook, or SQLite generation does not prevent
a delayed or misbehaving writer from modifying a file after a lease expires or
changes hands.

Hosts that own an actual write boundary may opt in to mandatory enforcement via
`mcp_agent_mail_storage::host_authority::{HostLeaseAuthority, HostFencedMailbox}`
(`LeaseEnforcementMode::HostEnforced`):

- **Authenticated principal & session binding:** `HostLeaseAuthority::register_session`
  binds a host-authenticated `principal_id` and non-recycled `session_incarnation`
  to a canonical project and an exclusive `display_name`. Another authenticated
  session cannot steal or reuse an active display name, and revoking a session
  invalidates its leases immediately.
- **Canonical resource objects:** paths resolve canonically across `.`, `..`,
  trailing slashes, and symlinks (including dangling symlinks) inside the
  project's canonical root and reject escapes.
- **Monotonic issuer-qualified fencing generations:** every grant, renewal,
  reacquisition, or atomic rename allocates a strictly higher persisted
  `generation: u64` qualified by a persisted `issuer_id` — never recycled across
  release, expiry, or restart.
- **Atomic commit-boundary validation:** `HostFencedMailbox::commit_write` and
  `HostLeaseAuthority::commit_protected_write` / `rename_protected_object`
  revalidate issuer, live session incarnation, canonical path/inode identity,
  current generation, and strict expiry (`now_us < expires_at_us`) **under the
  exclusive boundary flock** together with the filesystem mutation. Stale,
  expired, released, or revoked tokens fail closed with zero byte changes.
- **Fail-closed mandatory semantics:** unavailable/offline authority,
  unavailable/regressed clock, or unsupported enforcement mode return typed
  `HostAuthorityError` values and **never** silently downgrade a mandatory lease
  to advisory mode.

## Run the real consumer fixture

```bash
bash scripts/e2e_embedded_mailbox.sh
```

The runner invokes the exact `embedded_mailbox` parent in the storage crate's
`it` test binary. That parent launches disposable initialization and restart
processes plus an intentionally wrong visibility control that must fail. The
fixture checks a committed send with deferred publication, successful repair on
retry, send/reply/ACK/reservation replay after restart, exact reply lineage in
canonical/outbox/inbox files and Git HEAD, independent read and ACK state across
restart, private thread/BCC reads, rotated-credential and hidden-delivery read
refusal, reservation conflicts, and ownership-limited release.
Three additional processes exercise an ACK that commits before its archive
publication fails, repair after restart without another ACK, and reconstruction
from a fresh Git checkout after a second restart. They verify outbox retirement,
preserved timestamps, cancellation, and absence of duplicate delivery.
The host-clock schedule starts at `1700000000123456` Unix microseconds and
uses a one-second lease. It requires a longer retry retention window. Five
child processes cover initial delivery, restart at the lease deadline,
readable-source salvage, Git-only reconstruction and the original key's
retention deadline. The two reconstructions use separate fresh Git checkouts.
The fixture expects a fresh send with the same key after Git-only recovery
and one microsecond past retention. A sixth child supplies the wrong owner
to the same lease checker and must fail with that specific diagnostic.

The script requires the successful parent test summary, all three result
markers and exactly one record for each clock phase. It prints the source revision, Cargo target selection,
compiler host, default feature selection, fixture/lockfile SHA-256, output log
path, and actual exit status. A zero-test match or failed build is not a passing
result.

The executable fixture is
[`tests/embedded_mailbox.rs`](../crates/mcp-agent-mail-storage/tests/embedded_mailbox.rs).
It uses temporary database/archive roots and does not need a live mail server.
