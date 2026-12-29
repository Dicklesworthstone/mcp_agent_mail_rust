# Changelog

All notable changes to [MCP Agent Mail (Rust)](https://github.com/Dicklesworthstone/mcp_agent_mail_rust) are documented in this file.

Versions marked **[Release]** have published [GitHub Releases](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases) with downloadable binaries. Versions marked **[Tag only]** have git tags without a currently published GitHub Release.

Release sequencing now lives in [docs/RELEASE_TRAIN_PLAN.md](docs/RELEASE_TRAIN_PLAN.md), and per-release sign-off packets should start from [docs/RELEASE_READINESS_TEMPLATE.md](docs/RELEASE_READINESS_TEMPLATE.md).

Scope window: [v0.3.40 → v0.3.41](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.3.40...v0.3.41)
and the [unreleased changes on `main`](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.3.41...main). Entries use git diffs, tag targets,
GitHub publication metadata, Beads records, and executed release receipts.
Publication dates are UTC; post-tag installer changes are identified separately.

## Release Timeline

Recent releases; the earlier version history continues below.

| Version | Published (UTC) | Status | Delivered capability |
|---------|-----------------|--------|----------------------|
| [v0.3.41](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.41) | 2026-11-21 | **Release** | FrankenSQLite 0.4.13 + `fsqlite-core` WAL-cert/archive-header fixes and `mimalloc` `no_thp` memory fix (GH#372, GH#387); bounded shared-inbox/reservation scans & paged reservation history (GH#374, GH#377, GH#385, GH#388, GH#399); backup retention & Linux reader protections (GH#373, GH#383); archive/agent reconciliation & integrity diagnostic hardening (GH#375, GH#380, GH#381, GH#384, GH#390, GH#391, GH#400); `am doctor reconstruct --yes --json` stdout purity (GH#386); `am service status --json` (GH#378); pre-commit guard plugin checks & custom-runner preservation (GH#397, GH#398); document attachments with image conversion enabled (GH#395); macOS fstat installer lock & Rosetta Apple Silicon detection (GH#376, GH#394); PowerShell installer & Windows snapshot fixes (GH#352); dependency updates (`comrak 1.1.0`, `minijinja 3.1.0`, `jsonwebtoken 12.0.0`, `nix 0.32.0`) |
| [v0.3.40](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.40) | 2026-11-01 | **Release** | Reservation writes staged outside the archive fence with a bounded 5 s wait (GH#351, GH#362, br-9ott5); background archive repair that resumes after restarts and survives source failures; automatic deletion and a byte limit for superseded backups (GH#355, GH#359); CLI reads served by the running local server (GH#368); request cancellation in write admission (GH#353); Windows checkpoint fixes, not yet run on native Windows (GH#369); in-process `age` passphrase decryption; cold-start backup rotation bounded to 1 s; dependency security updates |
| [v0.3.39](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.39) | 2026-10-13 | **Release** | Startup survives a small or full temp directory (GH#347); integrity guard accepts proven never-written orphan pages instead of staying red (GH#291); project-addressed shared mailboxes (GH#282, schema v33) and opt-in session-bound identity (GH#279); reservation writes staged outside the archive fence; FastMCP 0.13.0 from crates.io; share-export, pre-commit guard, search, CLI, web UI, TUI and installer fixes (GH#339, GH#346, GH#348) |
| [v0.3.38](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.38) | 2026-10-08 | **Release** | Server descriptor-leak fix (GH #333): one shared, bounded live read pool; FrankenSQLite 0.4.10 data-integrity update; background closeout replay and archive repair; CLI/TUI/search correctness fixes |
| [v0.3.37](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.37) | 2026-10-05 | **Release** | Safe mailbox upgrades after the v30 short-record incident (br-2hpuk); FrankenSQLite 0.4.9; Linux descriptor bound and descriptor-exhaustion reporting; stalled write-behind drain detection |
| [v0.3.36](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.36) | 2026-09-16 | **Release** | Windows/WAL recovery, contention and search fixes; six signed platform archives and matching GHCR images |
| [v0.3.35](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.35) | 2026-09-09 | **Release** | Lifecycle tokens over HTTP (PR #310 option c); bounded tmux probe readers; six-platform binary assets |
| [v0.3.34](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.34) | 2026-09-08 | **Release** | Windows UNC snapshots, bounded tmux identity probes, six-platform binaries and matching GHCR images |
| [v0.3.33](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.33) | 2026-09-07 | **Release** | FrankenSQLite 0.3.18 and signed self-update manifest verification |

---

## Unreleased

- The archive commit coalescer isolates bad batch members, gives healthy work a turn, and renders NUL bytes in Git messages as `␀` (GH#418). After eight chargeable failures it writes a private repair record in the Git directory and releases the request. Repository outages retain their work. Inconclusive errors count only when Git's tip has advanced since that request's preceding observation. `health_check` reports parked requests separately from successful drains.
- Archive-only recovery preserves read/ack receipts, contact decisions and recorded project/agent IDs through generation-bound recovery checkpoints and incremental archive records (GH#404). Cross-project messages resolve real archived identities before creating placeholders. Issued delivery cursors have a durable ceiling: a rebuilt ledger advances beyond it and explicitly expires old cursors; readable salvage retains its original ledger. Legacy archives without coordination records report their missing state, and malformed recovery metadata refuses promotion.
- Reservation paths containing a NUL byte are rejected before any mailbox write. This landed after the v0.3.41 tag (`dab8ab6b`).
- The server no longer dies with SIGBUS on the next request after its live `-shm` file shrinks. `fsqlite-vfs` is pinned to 0.4.13 plus that upstream fix (br-kp1in.33).
- A database that lost its newest rows, after a crash or a restore from an older copy, no longer issues reservation ids that the archive already holds (GH#441). The archive refused each of those reservations, and releasing one blocked all sends until files were moved by hand. The server now starts numbering after the archive's highest reservation id.
- `am guard check` reads a project's reservation files on up to four threads (GH#354). It reads every reservation ever made, and one by one that took seconds on an archive of 43,000 files that was not in the page cache. The hooks from `am guard install` have their own scan and are unchanged.
- The server reports ready about 8 seconds sooner after every start. `/health` and `READY=1` wait for the search index to be verified, and that check used to sleep for 8 seconds first (br-kkyxx). `AM_STARTUP_SEARCH_BACKFILL_DELAY_SECS` still sets a delay.
- A server start copies and checks the whole database two times fewer (br-eru3j). The ordinary health check and the stricter one that forbids sidecar cleanup kept separate 30-second verdicts, so the second always repeated the first; one check now answers both, unless it needed cleanup. Readiness checked another private copy of the database it had just opened; it now checks the open one. Each copy also carries the engine's record of its one-time integrity pass, which every check used to repeat. Together with the change above, and compared with v0.3.41 built the same way, a new server on 5,000 messages is ready after 3 seconds instead of 12, and a later restart takes 3 to 5 seconds instead of 12.
- A server on a very large mailbox is ready much sooner, and its first sends no longer time out (GH#382, br-h54a3, br-kp1in.116). The first send, every health check and several steps of a start each read all archived message files again, which takes longer than a call may last once those files have left memory. A file that has not changed is now read once per process. The engine's full check of the database ran twice per start and now runs once, and the archive is read beside it instead of afterwards. With 203,000 messages, 2 CPUs and 4 GiB a server is ready after 74 seconds at the first start and 26 to 32 at later ones, instead of 250 to 320, and no send fails. One cold restart of v0.3.41 failed all 20 sends.
- A missing message file is put back, and the archive's Git index is kept up to date, on archives of up to about 450,000 messages (br-eywzw). The repair stopped above about 120,000 messages and the index above about 160,000, and `health_check` said nothing about it.
- The archive's Git index catches up after a process that stopped right after a commit. Until the next commit, `git status` in the archive showed that commit's files as deleted or changed.
- `am doctor health` says so when a mailbox has a write-ahead log without its `-shm` file, for example after a killed command or an incomplete copy (br-5f9al). Commands refuse such a mailbox while no server runs, but health called it healthy. It now exits 1 and names the way out: start the server or run `am doctor repair --yes`.
- Take snapshots of a mailbox with `cp -a`, not with hard links (`cp -al`) (br-n28xo). The server now keeps recovery journals in `recovery-state/` and does not open a mailbox where one of them is also linked under another name, because writing it would change the snapshot as well. The error names the file and the way out: stop the server and put a copy of the folder in its place. A mailbox of v0.3.41 has no such journals, so an older linked snapshot does not stop the upgrade.
- An idle server needs a little less memory than v0.3.41, a starting one more (br-kp1in.147). With 50,000 messages it rests at 76 MiB instead of 91. Peaks are higher: 367 to 419 MiB instead of 347 to 382 with 5,000 messages, and with 203,000 messages 2.0 to 2.2 GiB instead of 1.2 to 1.4 at the first start and 0.9 to 1.5 instead of 0.8 to 1.5 at later ones.
- Many agents can write at the same time without waiting as long for each other (br-kp1in.13). All writes share the database's one writer. A first message took it three times for each new recipient (request, approval, notice) before its own turn; now one turn approves up to eight recipients at once, and their notices are stored together with the message. A send, a receipt or an acknowledgement no longer recounts a whole inbox while the others wait. A receipt flushes the archive's seal to disk before it takes the writer, no longer while it holds it, and a connection keeps its compiled statements after a commit instead of compiling them again in its next turn. In three 20-second runs in turn with 60 agents on 10 cores (glibc builds), first messages between strangers go out at 10 to 15 a second instead of 5 to 7, and the slowest 1% take 5 to 9 seconds instead of 13 to 14. Between agents who already know each other it is 14 to 19 a second; v0.3.41 managed 14 to 18 in two of the runs and stood still for 20 seconds in the third. One run of the eight-minute swarm test on the same machine delivered 45% more messages, and the slowest 1% of sends took 6.3 seconds instead of 14.8, still above the 5 seconds that the test allows. The static (musl) build gained less when it was last compared, with an earlier state of this release: first messages at 26 to 30 a second instead of 18 to 22, and about 10% fewer between agents who know each other.
- Backup cleanup removes empty rotation directories on hosts where the mailbox owner is logged in. One process whose descriptors the kernel hides (`sshd-session`, `ssh-agent`, `systemd --user`) used to refuse every one of them, so they accumulated (br-5nr0m).
- Automatic backups continue after a mailbox database is rebuilt. Backups of the earlier database can't be deleted safely, but they filled the image limit, so after a rebuild backups could stop for good. They now count towards the byte limit only. Cleanup also stops reporting unfinished work once it has tried and refused every remaining backup, which used to postpone the next backup on every pass (br-zrvju).
- Reservations that cleanup releases reach the archive again in a mailbox whose database has no generation yet (br-qua0x). The archive refused those records and kept showing the reservations as held.
- When cleanup refuses because the mailbox directory or a backup is writable by group or others, the message names the path, its mode and the `chmod` that corrects it (br-zrvju).
- The browser dashboard crate builds from published FrankenTUI 0.7.0, the version the server uses, instead of a sibling checkout that had moved on (br-s351e). On the Dashboard screen `/` opens that screen's own filter, as it does in the terminal.
- Share exports no longer publish BCC recipients. The default `standard` preset kept them in the exported database, and the message pages listed them as ordinary recipients. `standard` and `strict` now also redact credentials in thread IDs and topics, which reached the viewer's page names and search index. Export again to replace a bundle you already published (br-kp1in.157).
- `am share static-export` publishes only what its new `--scrub-preset` allows, with the presets of `am share export` and the same default, `standard`. It used to render pages straight from the mailbox, so credentials, project paths and BCC recipients went onto the site, and with `--project A` the landing page still showed project B's messages. Pages now come from a private scrubbed copy, and the search index also covers messages that no inbox holds. Export again to replace a site you already published (br-n6lau).
- One row that refers to a deleted agent or project no longer keeps the server from starting (br-gihfx). Startup counted such a row as repairable, the repair left it in place, and the server exited; `am doctor repair` reported success and changed nothing. The server now starts and keeps the row, and `am doctor check` names its table.
- `am doctor fix` no longer stops the server of another mailbox (br-xp0uo). If one health probe failed, it stopped whatever listened on the configured port, even when `DATABASE_URL` and `STORAGE_ROOT` named a different mailbox. It now leaves such a server alone and names it.
- `am doctor fix` stops a server only after its health probes have failed for 20 seconds (br-zliks). One failed probe was enough, so it could stop a server that was still starting or briefly busy, and agents running it in turn kept stopping each other's fresh server. A server that has frozen for good is still stopped.
- A queued `am mail send` is delivered once (br-kp1in.148). If the server stored the message but its answer was lost, or the client was killed before it wrote its receipt, `am mail replay-queued` sent it again. A send is now also queued when the server closes the connection in the middle of its answer.
- Releasing or renewing many file reservations in one call no longer damages their index (GH#439, br-l8gax). When C SQLite had written the mailbox last, for example after a migration, a repair or an import, the engine kept a stale free-space pointer on an index page. The call reported success, and `integrity_check` then reported "free space corruption". `fsqlite-btree` is pinned to 0.4.13 plus the upstream fix. The next server start repairs an index that is already damaged, and so does `am doctor repair` (br-2fuu6). Both rebuild the indexes of that table and keep every row; before, they rebuilt the whole database from the archive.
- Two processes that write to one mailbox at the same moment can no longer give the same database page to two tables (br-kp1in.146). This concerned single statements outside a transaction, such as delivery receipts and search history. `fsqlite-pager` is pinned to 0.4.13 plus the two upstream fixes for writers that overlap.
- A single write outside a transaction, such as a delivery receipt or a search history entry, no longer waits out its whole busy timeout while nobody else is writing (br-kp1in.146). After a checkpoint a connection could count fewer commits than there were, and the engine then refused each of its attempts as outdated. `fsqlite-core` and `fsqlite-pager` are pinned to 0.4.13 plus that upstream fix. v0.3.41 has the fault too.
- Agents that send, read and acknowledge mail at the same moment no longer bring the server to a halt for up to 20 seconds (br-dw0vz). A write that waited for another connection's transaction kept that connection from committing, so both stood still for the whole busy timeout, and every other write with them. `fsqlite-core` is pinned to its 0.4.14 revision plus that fix. With six agents that also mark their mail read, v0.3.41 stood still for 20 to 30 seconds in each of three 15-second runs; now the slowest call took 0.2 seconds.
- A read-only check of the mailbox has closed its files when it reports back (br-tpcu5, br-ixu46). It used to close them a few milliseconds later on a thread of its own, and held the lock that admits other processes until then. The next step could be told that the database was busy although nobody was using it, and a private copy could be removed while it was still open. This applies to health and integrity checks, inventories, backups, exports and the read commands of `am`.
- Reading and acknowledging mail costs more than in v0.3.41, because each receipt is also recorded for archive-only recovery before the call returns (see GH#404 above). With six agents `fetch_inbox` takes about 0.05 seconds instead of 0.025, `acknowledge_message` 0.05 instead of 0.02 and `mark_all_read` 0.04 instead of 0.02; sending takes 0.03 instead of 0.04. Marking 500 messages to a whole project read takes about 2 to 2.6 seconds. v0.3.41 took 0.9 to 3.5 seconds in four of six calls and stood still for 20 seconds in the other two; it did not record such receipts in the archive at all.
- Large projects answer faster (br-nk0bk). Reads that name a project and a thread, sender or recipient went through every message of the project unless the mailbox had statistics, and sending did so twice. With 55,600 messages in one project a send takes 0.07 seconds instead of 0.38, a reply 0.05 instead of 1.4, `mark_all_read` 0.05 instead of 0.65 and a page of inbox events 0.04 instead of 1.0.
- Mailboxes from the Python server 0.3.5 can be moved here again (br-qxvh9). v0.3.40 and v0.3.41 refused its `messages.reply_to` column: `am migrate --force`, which the installer runs, stopped halfway, and `am upgrade` and `am legacy import` reported success for a database the server then could not open. Replies now keep their parent, and an import runs every migration a server start would. The next start completes a database that v0.3.40 or v0.3.41 left half-migrated.
- After `am upgrade` or `am legacy import` the next server opens the imported mailbox (br-f7odg). Nothing told it where the import was. With the Python archive in its usual place, v0.3.41 built a second mailbox inside that archive, without the contact approvals; otherwise it opened an empty one. The import now sets `DATABASE_URL` and `STORAGE_ROOT` in `config.env`, unless that file already selects another mailbox in use; the receipt then says so. `--json` prints only JSON, `am legacy status` finds the receipt, and the receipt names projects archived in Python, which are ordinary projects here.
- A Python mailbox that `am migrate` refuses, for example because of a column of your own, is put back as it was (br-i03cp). The restore compared Python's text timestamps with the already converted ones, took every row for lost, and left a file that neither server could read. Recovery comparisons between two databases with text timestamps also looked only at the year.
- One file release or acknowledgement that times out no longer makes the server refuse all mail until it is restarted (br-x6ufn). With the database locked for a long time, releases and acknowledgements answer within 30 seconds that they are queued, and are applied once afterwards. While sends are refused, `health_check` is red and names the reason.
- `standard` and `strict` share exports no longer spell out project directories in project slugs or attachment paths (br-ihwwv). A slug is made from the whole path, and it was in the database, page names and file names. `am share update` keeps the names it published. Export again to replace a bundle or site you already published.
- Messages sent from the web page as Human Overseer reach the Git archive and the recipients' signal files at once instead of through a later repair pass, and a refused one leaves nothing behind (br-kp1in.155). Marking 500 messages read there takes about 2 seconds instead of 23. Messages with the same timestamp keep one order across inbox pages, and the pages fit a phone screen without scrolling sideways.
- `am mail inbox`, `am agents` and the other database reads of the command line copy the mailbox's pages instead of rebuilding them, and check the copy once (GH#435, br-eru3j). On a 131 MB mailbox one read takes about 2.5 seconds. In v0.3.41 `am agents list`, `am agents show` and `am mail inbox` fail there after 22 to 24 seconds with "acquire timeout: no connections available".
- `am agents reap` works on large mailboxes (br-eru3j). On a 128 MB mailbox it ended in "acquire timeout: no connections available" and retired nobody; it now retires 236 idle agents there in 15 seconds.
- `am robot thread`, `status` and `message`, and `am robot navigate` for an outbox, look recipients up by message instead of reading every delivery (br-nk0bk). On a 131 MB mailbox a thread of 19 messages takes 0.14 seconds instead of 4.3, one message 0.2 instead of 0.8 and an outbox 0.1 instead of 0.6.
- `am robot status`, `inbox`, `overview`, `agents` and `reservations` answer sooner (GH#274, br-nk0bk, br-6eppj, br-l88aj). They filled a cache that no later command could use, and read every message and delivery of the mailbox. On the same 131 MB mailbox, which holds one project, `status` takes about 0.4 seconds instead of 10, `inbox` 0.15 instead of 2, `overview` about 1 instead of 30 and `agents` 0.25 instead of 1.4. With 2,000 messages sent to a whole project, `status` and `inbox` take 0.3 to 0.7 seconds instead of 1.2 to 5, and `overview` 0.15 instead of 2.5. In a mailbox with 242 projects and 203,500 messages `overview` takes 1 to 2 seconds and 100 MB of memory (5 seconds the first time) instead of 6 minutes and up to 3.7 GB.
- `am robot search` lists facets with the same count in alphabetical order. Their order changed from call to call.
- Paging through a search with a project, thread, sender or date filter no longer ends early after messages were deleted or moved. The filter counted towards a hit's score and that share grew, so every later hit ranked before the page's cursor and the next page came back empty. A deletion that changes how rare the search words themselves are can still shift a page.
- Deadlock notices of the air traffic controller are delivered when contact enforcement is on, and a failed one records its reason. They were refused every time. Only `AM_ATC_WRITE_MODE=live` sends them.
- One damaged message file in the archive no longer stops all mail (br-ls9h5). After a crash or a full disk had left one file empty or cut short, the next restart refused every send in every project while `health_check` said ok; a file with broken JSON kept the server from becoming ready at all. The file name still tells the message id, so the id stays reserved and mail continues. `health_check` names the file under `message_files`, and [docs/RECOVERY_RUNBOOK.md](docs/RECOVERY_RUNBOOK.md#damaged-message-file-in-the-archive) says how to put it back. A damaged file whose name carries no id still stops new messages, now with a red `health_check` that names it. If the database is lost too, the server no longer silently rebuilds a mailbox without the damaged message: it refuses to start and names the file.
- The air traffic controller's stop file `.atc_kill_switch` also stops actions that were already decided (br-v4ka0). It was read once per round, so notices and reservation releases from that round still went out: 23 of 24 in a test, now none. Deadlock notices it held back go out once when the file is gone.
- `am doctor undo` takes back every fix whose run left an intact manifest (br-2t5zs). It refused fixes to files outside the mailbox and its usual directories, although it had recorded what they were before.
- `health_check` stays green after an ordinary send (br-z6tn5). It counted the second for which the archive writer deliberately collects messages as pressure, so on an idle machine all of 40 checks made right after a send were red. A commit that waits longer than that still counts.
- A server or command that cannot write the shared folder for temporary mailboxes says so (br-w3fz3). Mailboxes below `/tmp` are kept in `/tmp/.am-ephemeral`, which belongs to the account that used it first. Another account got a bare "Permission denied", or an error about a file it had never named. The message now names the folder and `AM_EPHEMERAL_ROOT`, which selects another one.
- The server log no longer repeats the database engine's notice "WAL-FEC requires a caller-owned native runtime" (br-kp1in.26). It describes normal operation and came about 140 times a day on a busy server. Other warnings of the engine still appear.
- Security: a small, deeply nested JSON text no longer ends the server (RUSTSEC-2026-0650, br-d7e85). v0.3.41 is affected in two ways. Any client that may call tools could send it as a request over HTTP; requests without a required token were already refused. It could also be stored as a message, and then ended the server when somebody opened that message as a JSON tree (`J`) in the terminal UI. The server now answers such a request with status 400 and shows such a message as plain text. Over stdio a client can still end the process it started itself; that needs a newer `fastmcp`.
- ATC learning rows name a project by its slug, never by the path of its folder (br-kp1in.151). Rows for sent messages and for ATC's own decisions carried the path, rows for received messages the slug, so `am robot atc --project` reported one project as two. Event lists now also show the stored slug when a project is opened through a link to its folder or with a Git identity mode. Rows written before keep the path until they age out.
- `am share deploy verify-live` says "request timed out after 200ms" when a site does not answer in time (br-kp1in.139). It used to report "Resource temporarily unavailable (os error 11)".
- `am robot status` lists a journal of queued acknowledgements or releases that it cannot read, with the reason (br-kp1in.148). The replay of such a journal stops, but the status showed an empty queue.
- Event polls no longer get in each other's way (br-kp1in.126). A poll that saw a new event had to lock and sync a small file before it could answer, and was refused with `RESOURCE_BUSY` when another poll was there first: with two pollers and two senders that hit about one poll in ten. The server now reserves 1,024 positions ahead, so nearly every poll only reads that file. One that arrives while another renews the reservation checks the file itself instead of being refused: with 12 agents polling at the same instant, none of 20,328 polls was refused. After a rebuild from the archive, event positions therefore start up to 1,024 higher than before.
- `am inbox-events` and `am mark-all-read` say so when the server is overloaded (br-kp1in.126). Both first ask the server whether the address is right. A server with all 128 request slots taken refuses that question too, and the commands reported "invalid MCP ping response", which reads like a broken server. They now pass on the server's own reason. `am inbox-events` does the same when the server refuses the read itself, for example with `RESOURCE_BUSY`; that was reported as an "invalid server resource response". As before, no cursor moves and nothing is marked read.
- Whether `am doctor` may rebuild a database that cannot be opened no longer depends on how long its path is. The decision reads the reasons in the error, each cut to 200 characters, and each repeated the path: with a path of about 90 characters or more the reason itself could be cut off, and the inner check refused a repair that is allowed. A server start was not affected in any of three kinds of damage tried.
- `am robot search` without a running server finds its index again on Windows and wherever `USER` and `LOGNAME` are not set, as in many containers. Without either variable the index directory was named after the process id, so every call built the index from scratch and left another directory in the temporary folder. Windows does not set them by itself; its `USERNAME` is read now, and other systems fall back to the user id. Directories left by older versions are named `mcp-agent-mail-search-index-<number>`; nothing removes them.
- The search screen of the terminal shows what you type on a low terminal too (br-gdpmd). Padding took two rows of the input box. At 80x16 none was left, so the typed text and any error in the box were invisible, also in v0.3.41. On larger terminals the line with scope, type, sort order, hits and search time never appeared, nor did the request counters. The box no longer suggests `field:value`, which does not work with the default sort order; choose a field in the facet rail (`f`).
- Dragging a message onto a thread in the terminal moves the message you took to the thread you dropped it on (br-2inmw). On the message screen the program took the message above the mouse and used the thread above the mouse, so another message went to another thread, without a question. On the thread screen the message was right and the thread was the one below. Clicks had the same fault: on the search, message, thread and reservation screens they picked a neighbouring row, and in the search filters a click could change a different filter. All of this also in v0.3.41. The list of the Explorer ignored clicks and takes them now.
- In the terminal's action menu (`.`) the key shown beside an action selects that action (br-2inmw). For a reservation the menu shows `r` beside "Renew", but `r` and Enter released it, and `e`, shown beside "Release", and Enter renewed it, without a question. In the message menu `r` ("Mark read") and in the thread menu `/` had no effect. Also in v0.3.41.
- Releasing a single reservation in the terminal asks first and names the agent and the path (br-kp1in.154), as releasing several or forcing a release already did.
- A selected reservation, message or contact stays selected when the list changes (br-2inmw). The selection stayed on the row, so when another agent reserved a file or new mail came in, the next key acted on a different entry. Also in v0.3.41.
- Opening a message, thread, agent, tool, project or contact from another screen of the terminal lands on that entry (br-2inmw). When the target screen had not been opened before, or the message was not among the 50 newest, it showed whichever entry came first, and an acknowledgement then went to that message. The screen now reads its list before the next key, and also fetches an older message or thread. If the entry does not exist, a notice says so. Also in v0.3.41.
- "Send message" on an agent in the terminal writes to that agent (br-juzlq). With an agent of the same name in two projects the form opened in the project of the message selected last, so the mail went to the other project's agent, and the form did not say which project it was writing in. It does now. Also in v0.3.41.
- Agents, threads and contacts that share a name in several projects are kept apart in the terminal (br-juzlq). A jump from a message, a tool call, a search hit or the command palette landed on whichever came first. Two threads with the same id in two projects were shown as one, with both conversations and their unread counts added up. The palette showed the same project for both agents; it now adds the project to every title that occurs more than once. "Search in thread" searched the threads of that id in every project and keeps to its own now; words typed after it narrow the search, where they used to join the filter and find nothing. The contact list names the project beside an agent that exists in several, and the Explorer names the agent it is limited to; both looked the same for either project. Also in v0.3.41.
- The terminal no longer stands still on a large mailbox (br-ksb43). Several screens read the whole mailbox while they were being drawn, and screens in the background did so too, so any key could wait for them. With 203,545 messages and 12,236 agents Threads took 111 seconds to open in v0.3.41, Agents 22 seconds and then 112 more until it took the next key, now every screen shows its rows in under a second and the cursor keys answer in about 10 ms, also while mail comes in. The lists of threads, messages in the Explorer and attachments are now read beside the drawing, by key instead of through joins, and the agents and counts come from the reader that watches the database anyway. While a list is being read the screen says so. Also in v0.3.41.
- The terminal keeps up with a mailbox whose database is behind its archive (br-ksb43). For such a mailbox it shows a copy rebuilt from the archive, and that copy was never renewed: screens stayed at the moment of the start. A newer copy is now taken over, and the search screen keeps the chosen hit and its scroll position. An archive that grows from outside while the terminal runs, for example by a pull, is noticed as well; before, only screens opened for the first time after that showed the added mail.
- A search limited to mail received as to, cc or bcc looks the recipients up by message (br-ksb43). It read all deliveries of the mailbox before: 1.7 seconds in v0.3.41 at 203,561 messages, 0.07 now.
- Searches ordered by time, or limited by sender, thread, date, importance or product, answer sooner on a large mailbox (br-q28yz). They now find and sort the numbers of the matching messages first and read only the messages of the page; before, every match was read in full to be sorted. At 203,561 messages the first page took 1.4 to 3.6 seconds in v0.3.41 and takes about 0.15 now, across a product with the three largest projects 1.8 and 0.35, and the web page's search in one agent's inbox 2.1 and 0.2. The pages are the same. A search for mail received as to, cc or bcc that finds nothing still takes half a second.
- A screen that could not read the mailbox tries again after five seconds (br-ksb43). The Explorer, its pressure board, Search and Threads kept an error such as "database is busy" until new mail came or the reader pressed a key. A pressure board that could not be counted said "All clear"; it now says that the count failed, and a last full count stays on screen with its time. Also in v0.3.41.
- The tiles at the top of the terminal's home screen show their figures at every size (br-0im0c). At 80x24 and 160x48 all of them, and at 120x40 ten of thirteen, showed only a name such as "Messages" or "Ack Pend" and no number. Also in v0.3.41.
- The message list shows the subjects at 80 columns as well (br-u4i75). Marker, number, time, sender and project took the whole line there. On a short line the project label, the seconds and then the number now give way; the pane beside the list shows them for the selected message.
- The pane beside the terminal's message list and search hits shows the whole message (br-d06ra). Long subjects, recipients and paths were cut at its edge, the end of a long message could not be scrolled to on a small terminal, and in the tree of a JSON body (`J`) the selected line left the screen after a few steps. Also in v0.3.41.
- When an action in the terminal fails, its notice shows the reason across the whole width and stays for ten seconds. It was cut after about 44 columns, often before the reason began, and so was the name of an exported file. When the mailbox was busy, the notice now also says with what (br-ngvhr); it only said "Resource is temporarily busy".
- Panes and windows of the terminal say what they are (br-bxjs7). More than twenty boxes had a title that was never drawn, because the box had no line to carry it. The message list now shows how many messages were found and `[EDITING]`, the timeline its position, filters and verbosity, Tool Metrics which panel is which. The windows for a new message, a quick reply, a new reservation and saved presets have a title, the preset windows also a frame.
- A project name that does not fit in a list keeps its end, as in "…nkentui" (br-u4i75). Names made from paths begin alike, so all projects below `/data/projects` were labelled "[data-pro]". This applies to Messages, Threads, Reservations, Attachments and the Explorer's pressure board.
- While the terminal reads a large mailbox for the first time, Agents, Projects and Contacts say "Reading the mailbox..." from the first moment, no longer "0 agents" and then "Database context unavailable. Check DB URL/project scope and refresh." That text now appears only when reading failed.
- The terminal needs less processor time after every new message on a large mailbox (br-ksb43, br-54kdv). Whenever anything had changed, it joined all receipts with all messages again for the health column of the agents, and counted messages, agents and shared mail through joins as well: about 43 seconds of one core for each message in v0.3.41 at 203,561 messages, about 1 now. Messages of the last 30 days, the receipts of the listed agents, the counts of the projects and the shared messages are now read separately.
- The terminal's timeline shows tool calls that went wrong (br-d9zag). Every finished call was filed as a detail and hidden by default, whether it succeeded, failed or took 20 seconds, and with details switched on a failed call looked like any other. A call that fails or takes longer than five seconds is now a warning, a refused one a normal entry, and the line says `FAILED` or `refused`. The pop-up and the hint in the inspector follow the outcome too; they used to look for the word "error" in the result, so a message about an error raised an alarm and a failed call none.
- Every reservation on the reservation screen shows its own remaining time (br-2inmw). The bars stood one row too low, so from the second row on each showed the time of the reservation above it, also in v0.3.41. Sorted by remaining time, reservations that expire within the same second no longer swap rows from one refresh to the next.
- On the search screen the keyboard goes through the filters in the order they are drawn, the hits are visible at 40x10, and the syntax help no longer lets the text below it show through (br-2inmw).
- `am robot atc` asks for a look only at learning rows that nobody checked (br-5o9xy). Every row was stored as `legacy_unclassified`, also when its content had just passed the check for secrets, so the report called all of them redaction candidates. Checked rows are now stored as `metadata_only`. Rows written before keep their class until they age out. The new count `category_d_payload_rows` covers every row that holds free text, whatever its class.
- A server with thousands of active file reservations no longer stays busy when nobody asks it anything (br-kp1in.126). The worker that checks each active lease against the archive read every agent of the mailbox for every lease, and began the next round 30 seconds after the last. It now looks the holder up by key, and confirms a lease that the file and Git both hold without taking the archive lock or asking the database again, so it no longer competes with agents' own writes. A round that repaired nothing rests four times as long as it worked, at most eight minutes. With few leases it still starts every 30 seconds. With 10,200 leases and 11,477 agents an idle server used 78 to 94% of a core; it now uses 21 to 44% for the first 75 minutes, while it checks the whole mailbox once, and after that about 30% during a round and 2 to 11% between rounds.
- The server compares mail with its Git archive at less cost (br-p13nt). For every file it looked up, it read and verified the complete listing of that month's folder again. One pass now reads each folder once. The query for the recipients of a message no longer walks an index of all deliveries. With the same processor use the server checks about 520 messages a minute instead of 250 in a mailbox of 2,376 messages, and 310 instead of 190 in one of 55,600. Files lost in a crash are found and restored sooner, and the server is quiet again earlier.
- Two writes that reach the archive queue in the same instant no longer refuse each other (br-i7uab). Each takes a short lock to add its entry, and one that found the lock taken was told that the queue is unavailable, even when it was empty; the file then took the detour through the retry journal and reached the Git archive later. It now waits for its turn, up to the 100 ms that already applied to a full queue. A load test with 20 threads hit this in every run; with 60 agents on a server it was not seen, because their writes already queue at the database.
- An idle server asks itself less often whether it is ready. Its supervisor loop repeated the whole readiness check five times a second, about 1% of a core around the clock, although a new probe starts only every two seconds. It now runs the check only when a probe is due.
- Security: `am share decrypt` leaves no second copy of the decrypted text (br-uk8qn). It kept a hidden folder `.age-decrypt.<random>` beside the output, with the complete plaintext in it, and did not mention it. Whoever used `am share decrypt` with an earlier version should look for such folders and remove them. After a failed or refused operation the private folder is still kept and named in the error.
- `am share update --signing-key` keeps the signature it makes (br-csziu). For a bundle that was signed before, it signed the update and then removed that signature as "stale", unless `--signing-public-out` was given too. `am share verify` accepted the bundle all the same, because an unsigned bundle is valid. Whoever updated a signed bundle this way should check that `manifest.sig.json` is there.
- Share commands never overwrite or follow what appears at an output name while they work (br-kp1in.120). That covers ZIP and encrypted archives, deployment files and the file for the public key. `--signing-public-out` now refuses a file that holds another key, so a pinned key is not exchanged unnoticed; the same key can be written again.
- Share commands leave no hidden folders behind (br-kp1in.120). Every export and update left one or more `.snapshot-namespace.<random>` folders in the temporary folder, and a signed bundle was published with a needless `.age-sign.<random>` folder in it.
- Dependencies: `ammonia` 4.2.7 (RUSTSEC-2026-0716) and `curve25519-dalek` 4.1.4 and 5.1.0 (RUSTSEC-2026-0620). The first fault needs the tags `math` and `set`, and the web UI allows neither. The second concerns processors with AVX-512: a valid signature by a specially chosen key could be rejected there.

---

## v0.3.41 — 2026-11-21 [Release]

The [v0.3.41 release](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.41) points to `6eca1c4d` and publishes six platform archives with a signed checksum manifest. The versioned GHCR image has Linux amd64 and arm64 variants. The changes below cover the range from v0.3.40 through that tag.

### Release highlights (post-v0.3.40)

- **Mailbox engine, memory, and WAL recovery (GH#372, GH#387).** Advances the runtime mailbox engine to FrankenSQLite 0.4.13 (plus a core-only backport for transaction-bound archive headers and bounded zero-filled WAL certificate tail recovery), enables `mimalloc`'s `no_thp` feature to prevent transparent huge-page RSS amplification, and drops embedded Beads storage in favor of the external `br` CLI (GH#350).
- **Bounded inbox, thread, and reservation reads (GH#374, GH#377, GH#385, GH#388, GH#399).** Seeks shared-mailbox header pages by timestamp and bounds sparse unread/ack scans; admits healthy `summarize_thread` and product reads while writers are active; pages immutable reservation history snapshots for projects exceeding 10,000 reservations; bounds and cancels Git activity scans for `resource://file_reservations`; adopts cancel-correct SQLModel pool waiter cleanup and synchronous pooled connection retirement.
- **Reconciliation, integrity diagnostics, and CLI/doctor fixes (GH#375, GH#378, GH#380, GH#381, GH#384, GH#386, GH#390, GH#391, GH#400).** Suppresses repeated identical non-transient agent-profile reconcile conflicts; separates the agent-lifecycle archive repair toggle from message repair; reports archive agent lifecycle mismatches in `am doctor archive-verify`; tolerates legacy schemas without `reaper_exempt` during Python mailbox migration and defers client config takeover until migration verifies; isolates message-recovery identity scan budgets in >33k-message projects; requires exact orphan-page diagnostics so `NULL` in `NOT NULL` columns stays classified as structural; retries busy startup inventory for nightly `am agents reap`; adds machine-readable `--json` output to `am service status`; keeps `am doctor reconstruct --yes --json` stdout to a single JSON object (routing progress lines to stderr).
- **Guard, attachments, and installer fixes (GH#352, GH#376, GH#394, GH#395, GH#397, GH#398).** Preserves customized chain-runner pre-commit hooks during `am guard install` and requires the runnable `hooks.d` plugin in `am guard status`; allows non-image document attachments (e.g., `.md`) even when image conversion is enabled; verifies Unix installer lock identity with native `fstat` on macOS; detects Apple Silicon hardware (`hw.optional.arm64=1`) under Rosetta 2 in `install.sh`; hardens `install.ps1` interrupt/recovery and duplicate-checksum checks.
- **Dependencies.** Updated `comrak` to `1.1.0`, `minijinja` to `3.1.0`, `jsonwebtoken` to `12.0.0`, and `nix` to `0.32.0`.

### Persisted tool metrics: index growth and offline recovery (GH#372)

- **The mailbox engine moves to registry FrankenSQLite 0.4.13.** Both direct
  pins (`fsqlite` and `fsqlite-types`) and the runtime engine family in
  `Cargo.lock` advance together, with `fsqlite-core` patched to revision
  `e7ffeff4`. SQLModel is 0.5.1 with core, pool, and the FrankenSQLite driver
  patched to `ca959f89`. The locked Asupersync 0.5.0 revision is `2946438a`.
  The Beads integration uses the external `br` command.
  The published release contains the divider-aware B-tree sibling balancing
  fixes for descending index insertions ([upstream #521](https://github.com/Dicklesworthstone/frankensqlite/issues/521)).
  These prevent the sparse-leaf amplification of
  `idx_tool_metrics_snapshots_tool_ts(tool_name, collected_ts DESC)` that
  caused excessive database growth and memory pressure with metrics enabled.
- **Existing sparse pages require an offline rebuild.** Upgrading prevents
  the insertion defect but does not compact an already bloated mailbox.
  `PRAGMA integrity_check` can report `ok` on such a file. **Stop every server
  using the mailbox first**, using its supervisor, container manager, or
  terminal; keep it stopped throughout recovery. In the same configured
  `STORAGE_ROOT` and `DATABASE_URL`, run `am doctor drain`, then preview with
  `am doctor vacuum`, and apply with **`am doctor vacuum --yes`**. Without
  `--yes`, or with `--dry-run`, the command only previews. See the
  [complete recovery procedure](docs/RECOVERY_RUNBOOK.md#metrics-index-growth-and-memory-exhaustion-gh372)
  for backup, disk-space, verification, and restart steps.
- **Compaction now holds exclusive mailbox locks and retains a verified
  standalone backup.** Live-owner overrides and takeover cannot bypass the
  offline requirement. Message, recipient, identity, schema, and header
  witnesses are checked before and after the rewrite. A failed backup aborts
  before compaction; a failed post-check reports the retained backup and
  requires the server to stay stopped. Recovery never reconstructs messages
  from an archive as part of this command.
- **Background maintenance no longer VACUUMs the primary mailbox.**
  `DB_VACUUM_INTERVAL_SECS` controls only the isolated ATC telemetry sidecar.
  Main-mailbox compaction always requires the explicit offline command;
  checkpointing and ANALYZE remain available.
- **The same release includes bounded optional prepared-read hydration**
  ([upstream #492](https://github.com/Dicklesworthstone/frankensqlite/issues/492),
  `91df8b6b9`), including WAL-only growth. Its 8 MiB logical-image threshold
  is an admission bound for that optimization, not an RSS limit for the server.
  This upgrade does not by itself qualify the separate full swarm/RSS soak
  tracked by `br-kp1in.46`.

### Backup keep window and Linux reader protections (GH#373)

- **Eligible parked periodic images share the configured keep window.**
  `AM_BACKUP_KEEP_COUNT` now ranks periodic generations beside the database and
  in native `doctor/reclaimable/rotation-*` directories together, using their
  generation timestamps and collision suffixes. The publication slot and
  verified snapshot remain protected; interrupted or manifest-bearing recovery
  evidence retains its existing safeguards and publication-budget accounting.
- **Capacity-driven cleanup preserves the newer retained generations.** Keep
  selection and the reclamation queue now share the same timestamp, numeric
  collision-suffix and mtime ordering. Shortening the window removes `-99`
  before `-100`, including mixed resident/parked images with misleading copied
  mtimes. The progress cursor remains a fairness hint for expired generations.
- **Linux reader inspection no longer trusts session-daemon names.** A
  nondumpable process can keep a descriptor or mapping after changing its name,
  group, or capabilities. Such uncertainty is recorded explicitly. A terminated
  leader is exempted only with positive kernel evidence that its own file table
  and address space are gone, and surviving workers are still inspected.
- **A different procfs PID namespace no longer creates a false self-reader.**
  Cleanup identifies its retained descriptor using the mounted `/proc/self`
  identity. Its current descriptor table is inspected strictly before canonical
  verification opens a file, protecting same-process SQLite locks.
- **Live workers with private descriptor tables remain visible to retention.**
  Every worker's descriptors are inspected even while its leader is alive.
  Successfully inspected shared mappings are reused within the thread group.
  The cleaner excludes its retained descriptor only with matching kernel
  evidence of its exclusive flock; another thread reusing that descriptor
  number for an independent reader still blocks reclamation.
- **Verified-pin selection preserves existing same-process reader locks.**
  Retention performs a no-open lock check before inspecting each possible
  restore point, including an earlier candidate later rejected by verification.
  This checks actual current-table POSIX locks, allowing the pool's retained
  identity handle to coexist with read-only verification. Ordinary publication
  therefore does not strand cleanup or later exports behind its own witness.
  Without a verified fallback, a blocked pin refuses admission instead of
  becoming permission for a repair export.
  Shared snapshot selection for cooperating restore readers remains supported.
- **Exporter cleanup remains bound to its retained directory lease.**
  Preparation, publication and refusal cleanup now carry the actual admission
  handle. Snapshot authority must capture that same parent inode before file
  or empty-directory reclamation, so replacing a directory pathname cannot
  transfer an earlier exporter's cleanup authority to the replacement.
- **Transient procfs permission denials retry the actual reader inventory.**
  One retry after 5 ms rechecks descriptors, mappings and surviving workers
  within the same scan budget. A retained process-directory descriptor prevents
  PID reuse from redirecting the retry, including surviving workers.
- **Persistent procfs denials no longer disable verified periodic retention.**
  Only after snapshot authority proves a newer verified restore point, lineage,
  standalone recovery state and an unchanged owned namespace may it unlink a
  superseded periodic image with unobservable external readers. Known readers
  still refuse deletion. Hidden descriptors, `O_PATH` handles and memory mappings
  keep their original inode's bytes; the original pathname can disappear.
  This is an explicit unlink-safety policy, not a claim that an inaccessible
  process is harmless. Generic cleanup and incident deletion remain strict.
- **Unlinks with unobservable readers have separate accounting.** Reports expose
  their count and logical bytes without claiming that their allocation was freed.
  Post-unlink sync failures retain both this uncertainty and the existing
  completed-operation receipt, preventing blind retries after interruption.
- **Unconfirmed namespace mutations stop the current retention pass.** A
  completed rename or unlink followed by failed durability or namespace
  validation now refuses publication admission and preserves remaining
  candidates. A later inventory cannot turn that uncertain result into fresh
  export capacity during the same pass. Ordinary candidate-local refusals before
  mutation still allow other eligible candidates to make bounded progress.
- **Expired startup cleanup budgets defer snapshot admission.** Once inventory
  completes, a spent budget retains and accounts for the remaining files without
  admitting new backup-file reclamation or survivor verification work. The earlier
  empty-directory sweep checks its own deadline before acquiring authority.
  Deadline deferral does not invent an admission failure or create control files.
  The budget remains cooperative: inventory finishes and an operation already
  underway is not interrupted.
- **Post-attempt cleanup cannot replenish the repair-export allowance.** The
  producer keeps its durable one-repair reservation through completion and
  cleanup, including an unlink whose durability could not be confirmed. Only
  the next attempt's ordinary retention admission can clear that reservation;
  a smaller pathname inventory during the current attempt is insufficient.

The [GH373 validation record](docs/evidence/gh373/retention-validation.md)
preserves the earlier conservative-policy counterexamples and validation,
alongside the current unlink policy and its real-process and retention tests.

### Project adoption status and exit code (GH#366)

- **A refused `am projects adopt` now exits 1.** The plan ends with
  `- Plan status: refused; nothing was changed` or
  `- Plan status: executable; rerun with --apply to perform it`. Previously a
  refusal printed the same plan and exited 0, with or without `--apply`, so a
  script could not tell it from a planned or completed move. When either key is
  outside a Git repository, stderr also says that such a key cannot be re-keyed.
  The [operator cookbook](docs/OPERATOR_COOKBOOK.md) documents the
  same-repository requirement.
- **`am projects adopt` now resolves each key's Git common directory correctly.**
  Git prints that path relative to the key, but adopt resolved it against the
  repository root. Two directories at different depths of one checkout were
  refused, and keys one level below two repositories nested in a parent
  repository were treated as one repository.
- **A dry run reports an agent-name conflict as refused.** `--apply` refuses a
  pair whose projects share an agent name, but the dry run called that plan
  executable and exited 0. It now prints the refused status and the conflict
  and exits 1, as `--apply` does.

### Released-reservation prune warning (GH#362)

- **`am doctor archive-normalize --prune-released-reservations` warns when the
  prune will not last.** The reservation release reconciler republishes the
  release artifact of every released row still in the database. Unless the
  CLI's configuration has `FILE_RESERVATIONS_CLEANUP_ENABLED=true` and a
  non-zero `FILE_RESERVATIONS_RETENTION_DAYS` no larger than the prune horizon,
  the command now says on stderr that pruned artifacts will come back.

### Other changes on main

- **Reservation reads stay available while a writer holds the lock.** Reservation and mail-activity
  reads take a fresh deferred snapshot and finish as read-only transactions, so listings no longer
  ask for the writer lock or checkpoint (0a8b0633, "fix(db): keep reservation reads available
  during writer contention").
- **Replays of committed acknowledgements no longer need writer admission.** An authorized replay of
  an ACK that is already committed is answered from the query-only pool with the original receipt
  timestamps. If the receipt can't be read, the request falls through to the existing transaction
  and durable outage queue (bee7e077, "feat(tools): replay committed acknowledgements without writer
  admission").
- **Lost reservation renewals are recovered without client traffic.** Bounded reservation
  reconciliation now advances the archive artifact's expiry when a database renewal committed but
  its archive publication was lost (6b2a0a9f, "feat(storage): recover lost reservation renewals
  without client traffic").

**Tests for these three commits.** Run on the tree of `main` at 7720c82a: 3fdda50c plus a test-only
commit that finishes the `assert_eq!` conversion of two queued-ack checks. No full-suite run is
recorded for this tree.

- `cargo clippy --locked --workspace --all-targets -- -D warnings`, with the repository's pinned
  nightly toolchain: passed.
- The 8 tests the three commits add: 8 passed (8 ran, 0 returned early). Four of them run their body
  in a re-executed child, and the parent asserts that the child printed `1 passed; 0 failed`.
  - db: `reservation_read_snapshots_remain_available_and_fresh_while_a_writer_is_active`.
  - storage: `lost_renewals_share_the_four_write_budget_and_finish_the_round`,
    `renewal_and_ordinary_terminal_writer_share_publication_ownership`,
    `renewal_preserves_conflicting_intent_that_survives_only_in_head`,
    `renewal_refuses_terminal_newer_foreign_or_conflicting_surviving_evidence`,
    `staged_renewal_observes_independent_source_commits_and_preserves_archive_winners`.
  - tools: `ack_receipt_read_outage_preserves_durable_queue_and_retry_claim`,
    `committed_ack_retries_remain_read_only_while_recovery_holds_admission`.
- An earlier run on the same tree passed 7 of the 8.
  `renewal_refuses_terminal_newer_foreign_or_conflicting_surviving_evidence` hit the 60 s child
  deadline in `isolated()` on a shared host at a load average of 52, and passed when the same binaries
  were run again. Run on its own without the deadline, it took 16 s, 64 s and 97 s as the load rose, so
  whether it fits the deadline depends on load (br-kw4yv).

---

## v0.3.40 — 2026-11-01 [Release]

Changes after the [v0.3.39 tag](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/tree/v0.3.39)
(504 non-merge commits). Many of these commits were written where the Rust tests could not be run,
and the bullets say so where a commit does.

### Upgrade notes

- **No schema change.** No commit in this range adds a migration or changes `PRAGMA user_version`;
  the mailbox stays at schema v33.
- **File reservations can now fail after the lease is committed: `RESERVATION_ARCHIVE_UNAVAILABLE`.**
  `file_reservation_paths`, `renew_file_reservations` and the macros that call them return this
  recoverable error when the reservation's archive artifact, the file the pre-commit guard reads,
  cannot be confirmed on disk:
  - the archive publication fence stayed busy for 5 s, or the project's archive lock was busy;
  - the write failed or was refused;
  - disk pressure is critical.

  The database lease is kept (`db_committed: true`); follow the error's `do_not_edit` and `recovery`
  fields. v0.3.39 waited for the fence without limit, and reported a failed or skipped artifact
  write as success (3f550ad1, fdece065, 757d309a).
- **Retired and deregistered agents cannot reserve files or build slots.** `file_reservation_paths`,
  `renew_file_reservations`, `acquire_build_slot` and `renew_build_slot` answer `AGENT_RETIRED` or
  `AGENT_DEREGISTERED`. Releases and keyed replays of an earlier grant still work (ee135465,
  1160b3d9).
- **On Unix, superseded periodic backups are now deleted by default.**
  - **What is deleted.** With `AM_BACKUP_ROTATION_DELETE` unset, v0.3.40 deletes dated periodic
    backups (`<database>.bak.YYYYMMDD_HHMMSS[-NN]`) beyond the newest resident
    `AM_BACKUP_KEEP_COUNT` window (default 3). It also reclaims eligible periodic images
    previously moved into native `doctor/reclaimable/rotation-*/` directories, independently
    of that window. The Unreleased GH#373 fix above combines resident and eligible staged
    images into one keep window.
  - **Safeguards.** Nothing is deleted until a newer backup has passed a full integrity check.
    Incident backups, unknown names, symlinks and hard links are still only moved.
  - **Opting out.** Any explicit value other than `1`, `true`, `t`, `yes` or `y` keeps v0.3.39's
    move-only policy. Under move-only retention, and on non-Unix systems, automatic backups stop once
    `AM_BACKUP_KEEP_COUNT` + 3 periodic images exist (6 by default) and fail with "periodic backup
    retention budget exhausted ..." until retained backups are reclaimed.
  - **No undo.** Deleted backups do not come back after a downgrade (c074c00c).
- **`AM_BACKUP_ROTATION_DELETE=true` no longer deletes incident backups unchecked.** It now deletes an
  evicted `.corrupt-*`, `.reconstruct-failed-*` or `.archive-reconcile-*` file only on Unix, and only
  when it is an older standalone SQLite image with a fully verified successor and the same mailbox
  lineage (94a8646c, 43911557).
- **`am doctor health` exits 1 in more cases.** These used to be informational:
  - `backup_retention:` is `fail` or `unavailable`;
  - `automatic_backup_staging:` is `fail` or `unavailable`;
  - retained recovery evidence crosses the resident alarm (`DOCTOR_RETENTION_ALERT_BYTES`, or 20
    times the live database).

  A pre-commit hook or CI step that runs `am doctor health` can start failing on a mailbox whose
  integrity is fine (b0a89e2c, 9ee03bbc).
- **The pre-commit guard drops the GH#299 rule.**
  - A released artifact from another database generation no longer hides an unreleased one with
    the same id.
  - After a mailbox rebuild, an old-generation artifact still marked active blocks commits again
    until it expires, or until `am doctor fix --only
    fm-archive-state-files-reservation-artifact-generation-normalize` quarantines it.
  - Run `am guard install <project> <repo>` again to update an installed hook (55ba1c90).
- **`AM_RECENT_COMMITS_SCAN_BUDGET` defaults to 1,000 (was 20,000).** It now limits every
  recent-commit walk, and the walk also stops after 100 ms. `whois` then adds
  `recent_commits_truncated: true` (8c24c9f4, 4fb1d577).
- **A `reply_message` retry with an idempotency key stored before the upgrade conflicts.** The reply
  fingerprint now records whether `to`, `subject_prefix` and `ack_required` were given. Such a retry
  answers `IDEMPOTENCY_KEY_CONFLICT` for as long as the key is retained (`AM_IDEMPOTENCY_RETENTION_SECS`,
  default 24 h), and the same happens after a downgrade (df181a75).
- **Installers and `am self-update` check which release a signed manifest names.** The minisign
  trusted comment of `SHA256SUMS.minisig` must read one of:
  - `mcp_agent_mail_rust v<version> SHA256SUMS`;
  - `mcp_agent_mail_rust v<version> <40-hex commit>`;
  - `mcp_agent_mail_rust v<version> source <40-hex commit> SHA256SUMS`.

  Every release from v0.3.31 on uses one of these forms. Anything else is refused with "Signed
  checksum manifest does not identify the requested release" (d8006a7d).
- **`am share export` refuses blank and ambiguous `--project` values.** `--project ""` alone used to
  export every project (5c43a291).
- **New files beside the database.**
  - Background repair workers save their progress, each with a `.json.lock` sibling, in:
    - `.am-active-reservation-reconcile-<sha256>.json`;
    - `.am-reservation-reconcile-<sha256>.json`;
    - `.am-agent-reconcile-<sha256>.json`.

    (0e229e0d, a22abcd9, 9e014eed, 2ec7a4c5, 569682f4)
  - `.am-message-reconcile-<sha256>.json` moves to version 2. The first start after the upgrade,
    or after a downgrade, rejects the other version's file and rescans from the beginning
    (b2be8253).
  - On Unix, verified-backup metadata publication and verified restore take
    `<database>.bak.authority.lock`, which is created once and never deleted (bf2c5280).
  - The first verified backup copies an old v0.3.13–v0.3.30 `<database>.bak.meta.json` to
    `<database>.bak.meta.json.legacy-<sha256>.json` before replacing it (87313bdf, 6322f1a5).
- **Restore waits for recovery and retention.** `am doctor restore` and `am migrate` (`--rollback`,
  and the restore after a failed migration) fail with "... was deferred because another process owns
  the durable recovery-breaker election lock" while a recovery or backup retention holds that
  election (94a8646c).
- **Downgrading to v0.3.39.**
  - The automatic-backup journal is written as version 3 (`AMBACK03`). v0.3.39 refuses it
    ("automatic backup journal uses an unsupported version") and starts no automatic backup on that
    mailbox (a21d813f).
  - On Unix, a recovery-breaker record written from an offline fingerprint carries a `family1:`
    fingerprint. v0.3.39 rejects that record and refuses automatic recovery until an operator runs
    `am doctor repair` or `am doctor reconstruct` (decec8d7).
  - A v0.3.39 process on the same mailbox does not take `<database>.bak.authority.lock`.
  - Both downgrade effects come from reading v0.3.39's validators, not from running v0.3.39.
- **Changed answers that scripts may notice.**
  - `/health/durability` reports `durability_state: "degraded_read_only"`, `allows_writes: false`
    and a `write_gate` object while write-back is latched. `/health` and `/health/readiness` add
    `writes_refused: "DURABILITY_DEGRADED"` and still answer 200 (6d0ba390, 015a61da).
  - `health_check`:
    - reports `archive_db_parity` yellow when SQLite holds more messages than the canonical archive
      and no archive write is pending; `semantic_readiness` gains `archive_message_gap` (4fb1d577);
    - adds `retention.automatic_backup_staging`;
    - names each breached signal in the `pressure` contributor (9ee03bbc, 32c2c253).
  - `mark_all_read`, `am mark-all-read` and the web mark-all-read also mark the viewer's
    project-mailbox mail read, so `marked_count` counts it. Direct and project mail share one
    `limit` (954e99d4).
  - Project-mailbox mail now appears in:
    - `resource://views/acks-stale/{agent}` and `resource://views/ack-overdue/{agent}`, with
      `kind: "project"`;
    - the TUI Explorer;
    - `am robot status` and the local `am robot inbox` (4fcfaf4b, 195e6394, 9e614366, c7f67af9).
  - When the project-mailbox tables are gone but the mailbox shows it had them, inbox reads,
    `fetch_inbox_product`, `fetch_inbox_events`, the TUI Explorer and the acknowledgement views fail
    with `incomplete project mailbox schema; ...`. `am robot overview` fails the same way on a
    half-present schema. They used to answer with direct mail only (f8eeed88, b904f046, 97ec78f1,
    29bc08f5).
  - Concurrent first calls against a cold mailbox can get `RESOURCE_BUSY` ("database pool
    initialization is already in progress; retry the operation") instead of building their own pools
    (2661fa63, b342a402, 327647e8).
  - `SESSION_IDENTITY_MISMATCH` data carries `restriction` (`bound_to_other_agent`,
    `binding_evicted` or `eviction_history_saturated`) (142d0390).
  - The TUI Explorer no longer shows BCC recipients on inbound mail (0c0d28f0).
  - `standard` share bundles carry a `project_mailbox_deliveries` table (88e6e77e).
  - In builds with the default `hybrid` feature, hybrid search results carry a reciprocal rank
    fusion score and the reason code `hybrid_rrf` (4bd5a633).
  - Findings of `fm-mcp-config-files-wrong-http-url-or-scheme` for entries under `projects.<path>`
    use an escaped JSON Pointer (`/projects/~1repo/mcpServers/agent-mail/url`) (c569fbd0).

- **CLI reads go to the running local server when it serves the same mailbox.**
  - **Which commands.** `am robot thread`, `am robot message`, `am robot search`, `am robot inbox`,
    `am robot reservations` and `am file_reservations list|active|soon|conflicts`.
  - **How the server is chosen.** The CLI first reads `resource://config/environment` from the
    configured HTTP endpoint, with a 2 s timeout, and only on a loopback host. When the server's
    `database_url` and `storage_root` both match the CLI's mailbox, the read goes through that server
    with the configured bearer token.
  - **Fallback.** An unreachable server still falls back to the local read. Authentication, protocol
    and identity failures from a matching server are errors; the CLI does not quietly read the local
    files instead.
  - **Explicit `--server`.** It keeps its meaning (9c31bc19, 48026fe6, ec94cba9, 919dbcc3).
- **New fields in health answers.**
  - `health_check` adds `lexical_backfill` and `circuit_breakers` (8415d5f6).
  - `/health` and `/health/readiness` add `atc_population_hydration` (546563be).
  - `archive_db_parity` turns red, and `semantic_readiness` fails, once a gap where the database has
    more messages than the archive stays the same size for 30 minutes while no archive write is pending
    (dce91707).
- **New error codes.**
  - `request_contact` and `respond_contact` refuse a retired participant with `AGENT_RETIRED`, and a
    deregistered one, including an imported Python tombstone, with `AGENT_DEREGISTERED` (3a753b5c,
    548a0b89).
  - A pool exhaustion that reached the wire as `DATABASE_ERROR` is now reported as
    `DATABASE_POOL_EXHAUSTED` (fbaccb6a).
- **Browser mail actions now need a writer role.** Before this change an authenticated reader could send
  overseer mail, change inbox read receipts or confirm sibling relationships through the browser routes,
  despite the MCP write restrictions. Mail POSTs are now authorized before dispatch and before any mailbox
  is created. Configured writer tokens, explicit local bypass and deployments with RBAC disabled keep working
  as before (28b81435).
- **A client on another mailbox no longer guesses the default port.** Before this change a client that couldn't
  confirm its mailbox's owner sent its request and bearer token to whatever held 8765. Now only the default
  mailbox keeps the default endpoint, unless that port is visibly held by something else, which is an error. Any
  other mailbox fails before a request or token leaves, and takes its local path if no server is running
  (17788325, br-eos8u; see Known issues).
- **`am share decrypt --passphrase` no longer runs the `age` CLI.**
  - Decryption uses the `age` 0.11.3 library in process.
  - A terminal prompt does not echo. Piped input is read as one line and keeps significant whitespace.
  - An empty passphrase is refused.
  - `--identity` decryption still runs the external `age` (c2833b43, merge 10f511c6).
- **`am guard install ... --prepush` now also installs a post-commit hook.** Existing hooks get commit
  admission only after a reinstall with `--prepush` (c937e0eb; see the guard bullet).
- **ATC: `AM_ATC_POPULATION_LIMIT` now also caps liveness tracking.**
  - The setting already existed (default 4,096, clamped to 1–65,536).
  - Past the cap, new identities are refused.
  - After the first refusal, coverage is marked incomplete and automatic reservation releases are
    suppressed. This lasts until the ATC engine is reset, which a code comment says is "normally with a
    larger population limit" (89a67bc0).
- **Windows: reconcile checkpoints from earlier builds are rebuilt once.**
  - Checkpoint bindings now include the volume serial number and file index.
  - The commit says checkpoints with the older Windows binding are "conservatively" rescanned, so the
    first start after the upgrade should rebuild them. That is read from the code and wasn't run
    (52ea1edb).

### Known issues

- **Reservations can be refused when the archive fence is held longer than 5 s.**
  - **Why.** A grant's artifact write waits at most 5 s for the archive publication fence, then
    fails with `RESERVATION_ARCHIVE_UNAVAILABLE` (`detail` ends in `publication fence busy`). The
    lease stays held in the database until it is released or expires.
  - **On `main` at 3bfab5b4,** before 4d8f646f moved the canonical-ID scan out of the fence, paced
    60-agent runs on a heavily loaded host (load 17–47) refused about 12% of grants. v0.3.39 refused
    0.08% there: it waits without limit, but its reservation p99 reached 25 s.
  - **On `main` at 05af6966 with the 5 s wait,** three paired runs at host load 7–14 refused none of
    2,658 grants (v0.3.39: none). Reservation p99 was 0.9–2.2 s, against 12.1–15.4 s for v0.3.39.
    No fence hold reached 2 s.
  - **At saturation,** paced 60 agents at a 2 s period, about 4–7% of grants are refused.
    - In those runs the fence is busy about 97% of the time, in holds of at most about 220 ms. Refusals
      there are a matter of admission fairness, not of long holds.
    - On beb193c5 two such runs refused 16.5% and 23.7%, failing br-9ott5's 1% probe.
    - Give-way (gw29, three paired windows) cut that from 202.9 to 75.7 per 1,000. Sends, send latency
      and the below-saturation refusal rate did not get worse.
    - On 98c7a0e4, with give-way, br-9ott5's own probe (one 60-agent arm, 2 s period) refused 5.4% and
      7.2% (p2probe2), and three more such runs 4.1–7.0% (df26's control arm).
    - With short direct holds (below), three such windows refused none of 7,899 grants, against 610
      for the same base without them (sh27). br-9ott5's closing probe passed on the release build of
      b01df8d5: in two 60-agent runs at a 2 s period, 0 of 2,633 grants were refused in each, and
      reservation p50/p99 was 0.23/1.36 s and 0.31/2.53 s at host load 2–10 (p2probe3). Later fence
      changes (82e2a027, 6a8474ef, e778ae39, 8df5af58, fe8ed321, 3f714ab9) haven't been measured at
      swarm scale.
  - **Not yet re-measured:** the heavily loaded host on the newer base.
  - No open bead tracks the loaded-host re-measurement.
- **Swarm load.** Archive convergence after load and write-behind progress are still open
  (br-9ott5, br-kp1in.13, br-kp1in.35). Several changes below shorten how long background work holds
  the archive fence, but they cite no swarm-scale measurement. Retained-mailbox probes still fail the
  300-second quiet-convergence requirement (orphan 20195, eedae388), and sw27 on b01df8d5 left 2 crash
  orphans unvisited (br-bx73n).
- **Open GitHub issues.** GH#343 (Linux lock loss), GH#351, GH#353 (pool start-up), GH#354 (idle CPU
  in `am serve-http`), GH#359 (backup growth), the canonical-message scan of GH#362, GH#364, GH#365,
  GH#368 and GH#369 stay open. The commits below address parts of them, including GH#364 (c937e0eb),
  GH#368 (b6c94d95, 282404e2) and GH#369 (Windows checkpoints, not run on native Windows).
- **`full_archive_preserves_schema_authority_and_unknown_payloads` fails on FrankenSQLite 0.4.10.** The
  full-archive copy has `user_version` 0 instead of 231. The bug is in the published 0.4.10 engine
  (br-kp1in.52; merge 10f511c6).
- **Engine read conflicts (FrankenSQLite #457).** Concurrent commits can make a read fail with `RESOURCE_BUSY`
  ("snapshot conflict on pages: pager publication advanced between metadata bind and reload transaction").
  No data is lost. In the smoke on b01df8d5 this happened 1–3 times per run on `send_message` and
  `fetch_inbox`. The fix is FrankenSQLite 93dd2b5fe, which is in no published release.
- **Whole-database reads after a commit (FrankenSQLite #492).** On FrankenSQLite 0.4.10 the first read after
  any commit reads the whole database into memory, and every pooled connection of `am` can do this. The
  upstream issue measured 200 ms at 82 MB, 1.65 s at 658 MB, and about 7.4 GB of RSS and 40 s at 3.2 GB. An
  engine with the fix (FrankenSQLite 91df8b6b9) sat at 1,255 MiB RSS after 15 idle minutes against 2,096 MiB
  (br-kp1in.44, br-kp1in.46). The fix is in no published release.
- **Swarm send latency.** The rs27 smoke on b01df8d5 against v0.3.39, both orders, did not meet the release
  trigger: `send_message` p99 was 6.18 s and 4.41 s against 3.72 s and 3.56 s, and "zero tool errors" failed.
  sw27 attributes the p99 to closed-loop saturation, because this code acknowledges 34–39% more sends.
  Reservation p99 went from 22–24 s to 1.2–1.5 s (br-bx73n).
- **Daemon memory (br-kp1in.44, open).** A v0.3.38 daemon reached 8.8 GB on a 72 MB mailbox after 10 days, and
  the cause is unattributed. This release bounds several retained structures but no soak has been run.
- **Startup time grows with mailbox size (br-asldx, open).** About 1.07 ms per message: 8.3 s to readiness at
  about 7k messages, with the same slope on v0.3.39. 63680407 removes one redundant probe, unmeasured.
- **The start-up integrity check runs before `am` listens.** On a loaded host it took about 0.8 s at 60 MB and
  5.8 s at 500 MB, and connections are refused during that time. v0.3.39 does the same check.
- **A cold start can spend about 1 s on old backups before `am` listens.** The worst case is about 1 s plus one
  backup's check, about 2.4 s at 500 MB, and connections are refused during that time. See
  Automatic backups and retention for the cost against v0.3.39.
- **Native Windows is unverified.** No GH#369 checkpoint fix and no share crypto publication change
  (br-kp1in.49, blocked) has run on native Windows.
- **Client token on the default port (br-eos8u).** On the default mailbox with no confirmed owner, the client
  still sends to the default port with its token unless that port is visibly held by something else.
- **Backup rotation inside a shared-pid sandbox.** Inside a sandbox that shares the host's process table, such
  as `bwrap` without `--unshare-pid`, `am` can't inspect other processes and refuses to rotate backups. The
  warning ends with `error: "/proc/<pid>/fd/<n>: Permission denied (os error 13)"`. Existing backups are kept,
  but once the retention limit is reached `am` takes no new automatic backups until it runs outside that
  sandbox. A sandbox with its own pid namespace avoids the refusal, though `am` then can't see readers
  outside it.
- **Automatic backups stop when retention can't make room (br-refused-pass-window-policy-q7mxt).** With 4 or more
  backups that retention can't delete, such as ones left by an interrupted export, `am` stops taking new
  automatic backups. Existing backups are kept, and backups resume on their own once enough of those files can
  be deleted.
  - With exactly 4, `am` takes one more verified backup and then stops at 6 images, so it ends up with one
    newer image rather than two older ones.
  - With 5 or more it repairs once at the first attempt, then stops at 8 images with 5, 9 with 6 and 12 with 9,
    keeping the images it has, because removing them wouldn't make room.
  - With 3 or fewer, backups continue: 3 shortens the window each hour and keeps 5 images, 1 keeps 4.
  - A same-user `sftp-server` session that outlives about 4 hourly publications stops new backups until it
    exits. Measured with one running for 9 hours: backups verified for hours 1 to 3, stopped from hour 4, and
    resumed on their own at the first attempt after it exited, with nothing removed. An `sshfs` session should
    behave the same, because it uses the same mechanism, but that wasn't run.
  - A service logs a warning on each attempt: `automatic backups have stopped`. On a terminal with the TUI,
    that line doesn't show.

### File reservations (GH#351, GH#362, br-9ott5)

- **Grants and renewals report a failed archive publication instead of succeeding.**
  - **When it is written.** A grant or renewal writes its `id-<id>-g<generation>.json` artifact
    before it returns.
  - **Admission.** That write waits at most 5 s for the process-wide archive publication fence,
    retrying with a pause of at most 1 ms, so shorter holds are waited out. A stalled holder still
    refuses within the budget, and a cancelled request stops waiting (3f550ad1, fdbfce4f).
  - **Give-way.** While such a write waits, the background writers that block on the fence (the
    write-behind drain, the commit coalescer, archive repair) pause for up to 5 ms before taking it.
    Back-to-back short holds can otherwise keep the fence busy almost all the time.
  - **Short holds.** The write stages and fsyncs its artifacts before it waits for the fence, and holds
    the fence only for the project locks, validation and renames. While the project's archive lock is
    busy it waits without the fence. A project's first write, which creates directories, still keeps
    the fence for the whole write.
    - At br-9ott5's probe load (one 60-agent arm, 2 s period, three alternating windows) grants were
      refused 0 times in 7,899, against 610 without this change. Reservation p50 fell from about
      3.2 s to 0.2 s and p99 from 11–16 s to 1.2–1.5 s. Median completion was 0.88x and median send
      p99 0.95x (sh27).
    - A reservation refused for contention no longer counts toward the archive circuit breaker.
    - `archive_direct_write_latency_us` for reservations now includes the wait for the fence.
  - **The error.** A fence that stays busy, a failed write or critical disk pressure ends the call
    with `RESERVATION_ARCHIVE_UNAVAILABLE`. It carries:
    - `db_committed: true` and `guard_coverage_confirmed: false`;
    - `committed_reservation_ids` and `current_reservation_ids`;
    - `do_not_edit`, the requested paths;
    - a `cause` (`archive_write_failed`, `disk_critical`, `archive_coverage_unconfirmed` or
      `archive_verification_failed`);
    - a `recovery` call.
  - **Recovery.** Repeat the request: an unkeyed retry reuses the agent's still-active lease ids for
    the same paths. For a keyed request, renew the listed ids and retry with the same
    `idempotency_key`.
  - **Keyed replays.** A keyed replay accepts only when each still-active lease's artifact matches
    it on owner, path, mode, expiry and generation (fdece065).
  - **Releases.** Releases and force-releases still succeed, and retry a failed release artifact in
    the background.
  - **Measured refusals per 1,000 grants**, paced 60-agent runs below saturation (6 s period):

    | Run | No wait | 500 ms wait | 5 s wait | v0.3.39 |
    |---|---|---|---|---|
    | `main` at baea07e2 (fl23) | 513 | 13.2 | | |
    | Older base (fb25) | | 61.7 | 3.8 | 11.3 |
    | `main` at 3bfab5b4 (b5c28, 3 windows) | | 271.3 | 120.0 | 0.8 |
    | `main` at 05af6966 (kp48, 3 windows) | | | 0.0 | 0.0 |

    - Within each run the arms ran concurrently on one host. The runs differ in base and host load:
      b5c28 ran at load 17–47, kp48 at 7–14.
    - The 5 s budget landed by owner decision. In fb25 at saturation it cost more 30 s
      `send_message` timeouts.
    - Receipts: `docs/evidence/release_smoke/2026-10-22_fl23-l2-on-fg_ab.json`,
      `2026-10-23_fb25-fence-admission-levers_ab.json`, `2026-10-24_b5c28-fence-budget-confirmation_ab.json`
      `2026-10-25_kp48-main-b5-vs-v0339_ab.json`, `2026-10-25_gw29-give-way-on-b5_ab.json` and
      `2026-10-27_sh27-short-direct-holds_ab.json`. See Known issues.
- **A late reservation write cannot undo a newer one.** Before renaming a generation-stamped artifact
  into place, the writer reads the published one under the fence and the project's archive lock. It
  refuses the whole batch, changing no file, if the batch would:
  - turn a release back into an active lease;
  - shorten a published expiry;
  - change the owner, path, project, generation or creation time.

  An artifact that cannot be read safely or exceeds 1 MiB is refused too. The project lock is taken
  without waiting (757d309a).
- **Reservation calls no longer scan the reservation directory once per lease (GH#362).** The
  reconcile-on-read check opens each lease's current-generation artifact by name and resolves legacy
  or missing names in one shared scan. Commit figures, lookup path only: 50 lookups among 16,500
  artifacts went from 434 ms to 44 µs, or from 750 ms to 7 ms by fallback (b87f948c, 9d5f8183).
- **The overdue-ACK scan (`ACK_TTL_ENABLED`, `ACK_ESCALATION_MODE=file_reservation`) skips inactive
  identities.**
  - Retired and deregistered recipients leave the scan, and no automatic `ack-overdue` reservation
    is granted for an inactive recipient or holder.
  - A grant is read back before its artifact is written.
  - Escalation reservations are stamped with the database generation, so a re-created database
    does not reuse an old artifact name.
  - A failed or cancelled scan read is closed rather than returned to the pool.

  (e74ea1f1, 1bdf0c7b, 2e520699, 0b694c35, ebc95a9e, aae3cb68)
- **Build slots.** Renew and release act on every lease file the agent holds in the slot. A stale
  hashed file no longer hides an active branch-keyed lease (21ad2c47).

- **Reservation writes stop when the MCP request is cancelled.** This covers direct reservation writes
  and the active/released reconcile-on-read paths.
  - A prepared write checks for cancellation while it waits for the project lock and just before it
    publishes staged artifacts.
  - A database receipt that is already committed is kept.
  - A cancellation that was actually observed is no longer counted as an archive I/O failure by the
    circuit breaker.
  - Recorded runs: 43 native tests (the admission module and FastMCP checks). Final native
    storage/tools runs were blocked (3f714ab9).
- **A queued broad release is dropped if its agent came back.**
  - A degraded-mode "release all" intent with no paths and no ids is abandoned when the agent was
    active again after the intent was queued. Otherwise it could release leases that the revived session
    had renewed in place.
  - Path- and id-scoped intents keep their behavior.
  - No run recorded (3a7a5934).
- **Build slots: another holder's lease file is never overwritten.**
  - An acquisition reads the stored holder under the slot lock before it stages a replacement. Neither
    the preferred nor the legacy filename lets it replace another holder's lease, even an expired or
    released one.
  - Non-regular and linked destinations are refused.
  - The commit says its tests were not run (59773c92).
- **A retried reservation request no longer waits for write admission.** A keyed retry reads its receipt
  through the live read lane first, so during recovery it gets its original grant back, sees current
  conflicts, keeps released leases, and fails closed if an active grant has lost its archive artifact. A
  miss takes normal write authority and resolves the project, actor and claim again (a3abfbbf).
- **A queued broad release can no longer revoke a holder that came back.** The intent's activity cutoff
  now reaches the final per-ID transaction and every retry rechecks the holder, so a heartbeat and renewal
  after selection keep the renewed leases. Accepted closeouts stay pending through exhausted retries until
  the database recovers (a5470ae3).
- **A cancelled request no longer abandons accepted releases.** Replay stops at its next boundary, leaves
  the journal as it was, and resumes under a healthy request. A cancelled foreground request still can't
  queue new work (5ac4dc24).

### Archive write-behind and the durability latch (br-9ott5, br-kp1in.13, br-6r7k2)

- **A write-behind batch's archive files are synced together.**
  - The drain used to `fdatasync` each staged file in turn while holding the fence. It now syncs up
    to 16 at once, and every file is still synced before any rename publishes it.
  - A message batch stages all its messages' canonical, outbox and inbox copies before renaming any
    of them, so a failure leaves no message half written.
  - Its pre-registered A/B was a loss and it landed by owner decision. The archive stayed current
    (39 against 4,056 messages behind at swarm end), but closed-loop completion took 1.06 times the
    baseline (`docs/evidence/release_smoke/2026-10-21_fg22-grouped-fsync_ab.json`, baea07e2).
- **Retries and panics release their hold.**
  - Message write retries release the publication fence while they back off (80b42457).
  - A panic inside a write-behind group is caught: every write of that group is recorded as a failed
    archive write, and the drain continues with the next group. Panic payloads are not copied into
    diagnostics (0c56d7ac, 157a921e).
- **Lock-free archive commits no longer parse the whole Git index (GH#362)** (062275fe).
- **The `DURABILITY_DEGRADED` refusal clears itself after verified repair.**
  - **How it clears.** When the write-back queue gives up on a message, the server keeps the failed
    message ids (up to 1,024) and hands them to background message repair. Once every tracked
    message has been re-read from the database and its archive copy verified in Git, sends are
    accepted again and the server logs `wbq_durability_recovered`. Failures that also carried
    referenced attachment files qualify.
  - **When it doesn't.** Unknown, changed or oversized failures, or more than 1,024, still need the
    operator clear (5f577775, 4625eb9b, ac929af8, d80ae716).
  - **Where it shows.** `/health/durability` shows the latch, and the refusal text says a supervised
    restart reruns the reconcile and that `am doctor repair` works after the server is drained
    (6d0ba390, 015a61da).
- **Contact and reservation notices no longer trip the durability latch (br-tsqvm).** Their archive
  JSON lacked `topic`, so the reconciler's copy differed and the queued write failed the canonical-id
  collision check. Commit figure: a paced 60-agent run lost 6,743 tool calls to "database is busy
  (recovery in progress)" (e65d3ad0).

- **Bursts no longer form one huge publication group.**
  - A message group is capped at 64 charged paths and 16 MiB of rendered copies, including recipient
    fan-out. An oversized bundle stays whole, as a group of one.
  - Between groups the drain honors the existing give-way to waiting direct writers.
  - Recorded runs: 12 native planner tests, and the old planner fails the burst-bound control. The
    storage build and the archive/Git regression did not run (8df5af58).
- **One conflicting path no longer splits a whole commit batch.**
  - The coalescer splits a repository batch into contiguous groups with disjoint paths and one author.
    Before, one repeated path made it commit every request separately.
  - Commit figure: a 32-request batch with sparse conflicts goes from 32 commits to two groups of 16.
  - Recorded runs: 12 native std tests, and 54 tests in the release-smoke helper suite. The native Git
    regressions did not run (fe8ed321).
- **A shutdown or restart of the write-behind queue no longer blocks requests.**
  - Request-path enqueue only tries to take lifecycle ownership; administrative callers still wait for
    it (9e2e4154).
  - A worker whose shutdown timed out stays registered, so a restart cannot replace its receiver or
    reset its accounting. A producer still holding the retired sender is refused (33878023).
  - No native run recorded for either.
- **Retry-journal entries are owned until they are retired.**
  - Recovery cannot queue a second copy of an operation whose publisher is still running.
  - A completed write whose journal move failed retries only the move. It is never reapplied, and its
    dead-letter record is never appended twice.
  - Blocked retirements rotate behind healthy queued work (a40050d6).
- **Recovered journals are read lazily.** Only the front entry of the ordered backlog is decoded.
  Corrupt and unreadable journals are kept with bounded retry, and retirement uses atomic no-replace
  moves (6c64b7df).
- **The fallback journal is durable on Unix before it reports `Queued`.**
  - The whole directory chain is synced after the rename.
  - If that sync fails, the result is `QueuedEphemeral`, and the file stays tracked for replay
    (a91eba17).
- The journal commits above (a40050d6, 6c64b7df, a91eba17) record no test run.

### Background archive repair (br-kp1in.35, br-kp1in.19, GH#353, GH#354)

The maintenance worker repairs archive copies of messages, reservation releases, active leases and
agent profiles from the database. None of these commits cites a swarm-scale convergence measurement.

- **Backlogs drain in bursts.**
  - Each lane runs up to 8 batches per turn, stopping at 250 ms of work. It used to sleep after every
    batch, so message repair healed at most 4 messages per second.
  - The fast cadence lasts until the history round completes, and lanes have separate deadlines, so
    one busy lane no longer wakes the others.
  - The first pass after startup reaches the oldest message at the catch-up pace.

  (fdcd0ea8, 1327848f, 8ad7e529, 3690d72d, 899033f0, b238255c, 32de1aac, 0520fbc9, 83226a89,
  a7fd02d3, 55de9849)
- **The message reconciler allows for archive lag.** A message counted as missing 30 s after it was
  written, so under write-behind lag the reconciler competed with the drain for messages still
  queued. The grace is now 30 s plus the age of the oldest unmaterialized archive write, capped at 10
  more minutes (f7d2b3cf).
- **Repair holds the publication fence less.**
  - An already complete message is confirmed from one pinned Git commit without the fence.
  - Identity checks run before the fence is taken.
  - Repair checks out its database connection before taking the fence, so an exhausted pool cannot
    deadlock against it.

  (c0131831, b6935d10, 3d840754, 3ff928b9)
- **Deferred work is kept, not skipped.**
  - Releases, active leases and agent profiles that could not be repaired go to bounded retry queues
    (1,024 ids, backoff up to 60 s) instead of waiting for the scan to wrap.
  - Busy admission is a short retry.
  - Disk-full, quota, out-of-memory and busy I/O errors stay retries instead of counting as
    conflicting evidence.

  (54699d6d, 9e092d2b, feb4041d, b27e9ce6, e2d8705b, 1ee01e57, bae5b720, 71c20505, af260057,
  6e8c7194, 292ba92c, 80b2feed, 127defb6, c8146df6)
- **Progress survives a restart.**
  - Scan positions and retry queues are checkpointed beside the database, bound to the database
    file, archive root and generation. They never authorize a repair on their own.
  - A message checkpoint from an earlier database generation is rejected.

  (0e229e0d, a22abcd9, 9e014eed, 2ec7a4c5, 569682f4, 58e8c5e7, 14c82cb3, b2be8253, 3d31f4f8,
  e78521a1, ad271ae5)
- **Workers restart themselves.** If the archive maintenance thread or the acknowledgement scan
  panics or exits, it is restarted after 1 s, with the delay doubling up to 60 s. The restart is
  logged as `archive_maintenance_restarted` (3821104c, 38f9fc5b, 7e0f35e1, 20f84f7a).
- **Repair pauses under critical disk pressure** (below `DISK_SPACE_CRITICAL_MB`). It keeps its
  cursor and resumes when space returns (d109029a, 4b2c8ad7, 5593a254, f7de0998, e2653221).
- **Message repair refuses unsafe histories and copes with large archives.**
  - It refuses to publish over hidden Git history: an unborn `HEAD` with retained refs, or
    conflicting identities left only in the index (ed61dabe, 45db4324).
  - It no longer gives up on archives whose index has more than 100,000 entries (59e43ba2,
    58ba97b3).
- **Archive-verified retention (`MESSAGES_RETENTION_DAYS` > 0) no longer stalls behind a busy project**
  (2e9818c5).
- **Degraded reads see other processes' archive writes sooner.** The cached archive-backed snapshot is
  rebuilt once another process finishes an archive write (1ec92f2a).
- **Reservation cleanup (`FILE_RESERVATIONS_CLEANUP_ENABLED=true`).**
  - Its release artifacts carry the database generation, so they replace the active artifact the
    guard reads.
  - A lease renewed or used during the cycle is not released.

  (f07eb310, fac55324)

- **Reservation repair keeps its progress after a source failure.** Failed SQL readers are quarantined and
  read panics are contained in the checkpointed release maintenance path. Pending retries, cooldowns and
  checkpoint ownership survive, so a later pass rereads current evidence and publishes the final artifact
  (9d58c545).
- **Restart catch-up reaches crash-window orphans sooner (br-kp1in.35).**
  - A restored forward cursor that lags gets a bounded newest-first startup scan (e5a82248).
  - Catch-up continues past a finished history round when the cursor still lags (789efef1).
  - A young message no longer lets an older one with a higher id slip past the cursor (22c648f5).
  - Pages that hold only cooling retries keep the fast cadence (e0fd03b6).
  - No native run recorded for any of them. eedae388 records that retained-mailbox probes still fail
    the 300-second quiet-convergence requirement (orphan 20195).
- **A busy archive no longer fills the retry queue with healthy messages.**
  - Only an explicit HEAD or epoch change counts as a retryable observation change, and it is rechecked
    under the guarded path.
  - Staged-index checks reuse one date-parent Git tree.
  - Recorded runs: native storage library 925/925 with 2 skips, and a focused batch 7/7 (eedae388).
- **Repair holds the publication fence less.**
  - On a busy project it tries the project lock once and defers. Unrelated reservations then publish
    (82e2a027; 115 affected native storage tests passed).
  - Warm-archive metadata is read without a preliminary fence (6a8474ef).
  - Profile entries that are already complete are confirmed without the fence (e778ae39).
  - Recovery admission is released between reservation repairs (6dcb7a41).
  - 6a8474ef, e778ae39 and 6dcb7a41 record no native run.
- **Source read failures and panics no longer stall a lane.**
  - A failed or panicking reader is retired and the record is retried.
  - Cursors and scan hints are published only after the whole bounded selection succeeds, so a one-slot
    maintenance pool recovers.
  - No run recorded (77ef6614, 672dd764, 2fe4f3cb).
- **A committed non-directory ancestor is a conflict, not an empty path.** Message repair refuses it and
  leaves HEAD, the index and existing copies alone. No compilation or run recorded (972d6f08, formatted
  in a7b92f27).
- **Large Git indexes are cached compactly.**
  - Path slices are reused after an exact match against libgit2's decoded names.
  - Encoded indexes over 16 MiB are cached when the decoded form fits the unchanged 32 MiB bound.
  - Recorded runs: four helper tests, including real Git indexes v2–v4 (0f0d62c8, 490de9b9).
- **Active-reservation discovery stays bounded on long histories (br-kp1in.19).** Released and expired
  history no longer widens a discovery page. No run recorded (2ebd1e42).
- **Reservation cleanup (`FILE_RESERVATIONS_CLEANUP_ENABLED=true`) no longer holds database admission
  across Git probes.**
  - Workspace scans and Git commands, which have a 120 s default budget, run without a database lease.
  - The original generation is rechecked before the atomic release.
  - Lazy cleanup pools are initialized before counted write activity.
  - No native run recorded (ed7ad0e8; the release build was fixed in 8fa6bea3).
- **Windows checkpoints (GH#369).**
  - v0.3.39 on Windows logged `message_archive_checkpoint_unavailable` with "Incorrect function. (os
    error 1)" about once a minute, and kept no durable progress.
  - Path validation now checks a drive prefix together with its root (e460081d).
  - fs2's lock-contention error is recognized as contention (e795a951).
  - Errors name the failing component, phase, error kind and OS code (1abf33ec, b12861ad).
  - Checkpoints and locks are bound to opened file identities (52ea1edb). Hard-linked sidecars are
    refused in every store (3b7933ca).
  - `docs/OPERATOR_RUNBOOK.md` documents the new fields.
  - Recorded runs:
    - Linux component tests (74 checkpoint and 3 path in e795a951; 29 and 3 in b12861ad; 54 in 52ea1edb);
    - a Wine reproduction of the old failure (e460081d).
  - **Not verified on native Windows.** Each commit says so, and GH#369 is open.

### Automatic backups and retention (GH#355, GH#359, br-kp1in.36, br-cdsge)

The operator cookbook section "Automatic backup retention and actual disk reclamation" describes the
combined policy (a7e7e094).

- **Rotation follows every automatic backup.** It ran only at server start, so a long-running server
  kept adding `.bak.<timestamp>` generations. It now runs after each proactive or verified backup.
  Operator exports and WAL/SHM copies are never counted or moved (c4ec2889, f8164f60, 9751c95a).
- **Superseded periodic generations are deleted on Unix (see the upgrade notes).**
  - A generation is removed only while a newer, fully verified snapshot is held under exclusive
    admission.
  - It is never removed if it is the verified snapshot, has companion recovery files, is a link, or
    changed since it was listed.
  - On Linux a backup that a process still has memory-mapped is not deleted.

  (c074c00c, f4738715, 4dc1434e)
- **Automatic backups have a byte limit as well as an image limit.**
  - **The limit.** A periodic export is refused when the projected footprint would exceed the larger
    of 512 MiB and `(keep_count + 3) × (database + WAL bytes)`.
  - **Cleanup.** Each cleanup pass attempts at most 128 candidates, and a shared cursor keeps refused
    old files from blocking the rest. Cleanup continues when an export is refused or fails
    verification. Empty rotation directories are removed, at most 128 per pass, so a large backlog
    drains over several passes.
  - **Repair export.** A mailbox over the limit with stale metadata gets one recorded repair
    export.
  - **Logs.** They report `bytes_reclaimed` next to `bytes_deleted`, `bytes_staged` and
    `bytes_retained`.

  (a21d813f, 4dc1434e, ac3e52e9, 43911557)
- **Retention stays out of the way of recovery.**
  - It holds the recovery election from selection to deletion, and does nothing while a recovery
    runs or a recovery receipt is unresolved.
  - Rotation holds snapshot admission across every move.
  - Snapshot metadata publication and verified restore exclude each other through
    `<database>.bak.authority.lock`.

  (94a8646c, 61b7900b, bf2c5280)
- **Old snapshot sidecars no longer block verified backups (GH#355).**
  - v0.3.13–v0.3.30 wrote an unversioned `.bak.meta.json`, sometimes under another spelling of the
    path (`/tmp` vs `/private/tmp`). v0.3.31–v0.3.39 could not use it, so no verified backup ever
    replaced it.
  - It is now accepted when its paths are consistent and normalize to this database, and the next
    verified backup preserves and replaces it.
  - `am doctor health` prints a `backup_retention:` line with `snapshot_metadata=`,
    `backup_images=<n>/<limit>` and the retained size, plus the next operator step.

  (87313bdf, 6322f1a5, b0a89e2c)
- **Integrity monitoring survives a failed open and a pool retirement.** The guard's worker exited for
  good when its first database open failed, which stopped periodic checks and automatic backups until
  a restart. It now retries with backoff from 1 to 60 s, and keeps its schedules when a recovery
  retires the pool (c7890ebe, 22ce92b9).

- **The mapped-reader check reads complete identities.**
  - Before deleting a backup, the check reads `fdinfo` in a fixed buffer and stops at the inode line.
  - It no longer accepts an inode number cut off at the 4 KiB boundary.
  - Recorded runs: 33 passed and 1 identical ENOSPC fixture failure, against 28/1 for the old code. The
    16,641-directory retention gate remains unqualified (7f188230).
- f2c2af9d only pre-sizes the procfs read buffers; its message records no measurement.
- **Moving a small directory into reclaim no longer fails on xfs.** xfs stores the parent's inode number inside a small
  directory in 4 or 8 bytes, so a rename between parents on either side of 2^32 changes the directory's size, and the
  move was reported as "reclaim source identity or size changed before publication". Directories are now identified by
  device and inode alone, and files keep the size check (9745aed2). On xfs the affected test failed 26 of 400 runs before
  this change and 0 of 400 after it.
- **A cold start spends a bounded time clearing old backups.** Rotation before the listener binds now stops at 1 s and
  leaves the rest to the background loop, whose caps are unchanged (9c89fd22). The worst case is about 1 s plus one
  backup's check, about 2.4 s at 500 MB. Before this change, 40 generations took 10.9 s and 128 generations 37 s.
  - This is still a cost against v0.3.39, which has no such scan, wherever a backlog exists: 40 generations went from
    142 ms to 1,218 ms, 128 generations from 193 ms to 1,230 ms, and 5 generations at 60 MB from 1,493 ms to 1,931 ms.
  - It is one-time if the backlog clears. After a background pass, the next cold start at 40 generations took about 57 ms.
    A server restarted before that pass pays again, about 1.45 s per start at 40 generations, clearing 3 each time.
- **A backup pass with refusals keeps the newest backups unless removing them helps.** The two newest backups now go only
  when that reopens publication, after every older file has had its try, and the older of the two goes first (7e9d2466).
  Before this change a pass that couldn't delete older files could remove both newest backups and gain nothing, and a
  one-second same-user `sftp-server` was enough to cause that, in 8 of 8 rounds. With it, the same row removes neither
  in 8 of 8 rounds, and neither do the rows with no helper or a four-second one.
- **A refused rotation names what refused it.** Reader-scan failures now name the `/proc` entry instead of reading
  "Permission denied (os error 13)" with no process in them, and a pass that removes newest images logs a warning
  with the number. What gets refused doesn't change (65221644, 807ce000).

### Health reporting (`am doctor health`, `health_check`, `whois`)

- **Retained backup stages are reported.**
  - `am doctor health` prints `automatic_backup_staging:` with the retained stage count against the
    limit of 3 and the byte budget.
  - `health_check` reports the same under `retention.automatic_backup_staging`.
  - Nothing is moved; the remedy names the paths to inspect after quiescing exporters (9ee03bbc).
- **The pressure contributor says what is under pressure.** For example: `memory rss=<bytes> bytes
  (<n> MiB), pressure=critical, configured critical threshold=4096 MiB`. A mailbox that is red only
  because of process memory now says so (32c2c253).
- **Archive parity reports an unexplained gap.** `archive_db_parity` is yellow, with "sqlite inventory
  exceeds the canonical archive by N message(s) with no pending archive writes observed", when no
  archive write is pending. Queued writes keep it green, and an archive with no content is compared
  too (4fb1d577).
- **`whois` history is bounded and says when it stopped.** It walks lazily from `HEAD` instead of
  sorting the whole history first (8c24c9f4).

- **A long idle archive gap turns red.**
  - The gap is a database ahead of the archive that does not shrink.
  - Its age is bound to the mailbox, database generation and file identity, and resets on progress, on
    pending writes or on an identity change.
  - After 30 minutes it makes `archive_db_parity` red and `semantic_readiness` fail.
  - No run recorded (dce91707, br-kp1in.35).
- **Readiness shows ATC hydration progress.** `/health` and `/health/readiness` report
  `atc_population_hydration`: status, backlog, age, progress and `inference_deferred_by_hydration`. The
  probe does no database I/O and never starts ATC. Its five regressions were not executed (546563be,
  br-hwney).
- **`am robot health` keeps the server's verdict.** It pins the selected database and archive before
  and after the call, and reports the server's worst verdict, pressure contributors and circuit failures
  even when local reads succeed. No run recorded (8415d5f6).

### Inbox reads and project mail (GH#282 follow-ups, br-qctx4, br-kp1in.40, br-v0ucm)

- **Direct inbox reads no longer grow with the rest of the mailbox.**
  - `fetch_inbox` reads the agent's receipts and the newest message headers page by page instead of
    joining every receipt to every message, and fetches bodies only for the returned window.
  - For a large inbox it walks the newest headers and stops once the window is complete.
  - Commit figures (whole server at 4 sends/s, against v0.3.38): read throughput 1.48x, read p99
    0.61x. A pre-registered growth gate measured 2.04x and 3.19x against a 2x bound and was
    overridden by the owner (4eeffcc8, ff4b89a5).
- **Unread-only and acknowledgement-filtered reads are linear in the agent's inbox.** Commit figure:
  47.4 ms against 245.4 ms at 10k messages (08c47009). Project-mailbox reads page through headers
  too (9d79aaf2, b3c26ef0), and `fetch_inbox_product` uses the indexed reader (e0693588, 2d020922).
- **Re-reading an already-read inbox takes no write lock.**
  - Only unread rows go to the mark-read write.
  - A mark-read write that is ignored, altered or fails to commit rolls back, and the rows are
    returned without `read_ts`.

  (fc693246, 9440ee75)
- **A send updates each recipient's `inbox_stats` row instead of recounting the inbox** inside the
  message write serializer. Commit figure: 43.4 against 29.1 acknowledged sends/s with 16 senders
  (6ba8038e, d29bd5bc).
- **Pages are read from one snapshot.** This covers `fetch_inbox_events` pages, Explorer pages, the
  web unified inbox, and direct plus project rows of one read. A concurrent commit can no longer
  produce a `next_cursor` past `tail_cursor` (f8eeed88, 00f324bd, b57ae1cf, 5db87e3e).
- **Project-mailbox mail shows up in more places.**
  - The TUI Explorer lists it as `project:<slug>`.
  - The pending-ACK views include it.
  - Mark-all-read covers it in one transaction.
  - `am robot status` and the local `am robot inbox` count and list it, with `via: "project"`.

  (195e6394, 0c0d28f0, 86a73a31, 4fcfaf4b, 954e99d4, 9e614366, c7f67af9, 56daaa4f)
- **Lost project-mailbox tables are an error, not an empty shared inbox** (see the upgrade notes)
  (b904f046, 97ec78f1).

- **`am robot inbox` reads one consistent snapshot through the local server.**
  - Priority top-N is selected across direct and shared mail in one read snapshot. Older urgent or
    pending-ACK mail is no longer pushed out by a capped window of newer mail (3020f2e6).
  - The server advertises `priority_v1` and serves it as `resource://inbox/<agent>?...&context=true`
    (919dbcc3).
  - Unsupported scopes and limits stay on the local path.
  - Native runs blocked in both commits. 549f9aba later records 15/15 inbox/priority tests passing.
- **Shared project mail counts in agent discovery and appears in outboxes.**
  - `resource://agents/<project>` unread counts include eligible shared deliveries.
  - `resource://outbox/<agent>` shows the project address of a project-only send.
  - Recorded runs: 9 SQL checks on in-memory SQLite. FrankenSQLite and mounted-resource tests did not
    run (7b16390a).

### Database start-up and locking (GH#343, GH#353, GH#357)

- **Pool start-up.**
  - The server keeps the four most recently used file-backed engines alive, so a write after a
    quiet gap does not rebuild the pool.
  - Only one caller builds a cold mailbox's pool.
  - A FrankenSQLite write-coordinator launch timeout is a busy error and no longer starts mailbox
    recovery.

  (92fd8025, 2661fa63, b342a402, 327647e8, ff859727, cb812574)
- **Linux: inspection no longer drops live connections' locks.** Closing any descriptor of a file drops
  every `fcntl` lock the process holds on it.
  - Periodic sidecar inspection now checks only the `-shm` file's metadata until the WAL is proven
    damaged.
  - The raw-open guard uses the pool's descriptor-free fingerprint.
  - As a result, `am doctor`'s `fm-db-state-files-recovery-breaker-tripped` now reports a tripped
    breaker on FrankenSQLite-managed mailboxes.

  (e42c361c, 65cf96c9)
- **Upgrading a mailbox whose archive is ahead (GH#357).**
  - The startup replay adds the message columns it needs in the same transaction, and leaves
    messages already in the database untouched, so a two-message delta no longer becomes a full
    reconstruction.
  - A failed reconcile keeps a healthy primary serving with the drift pending.
  - Startup messages no longer call this corruption.

  (e9b61b29, 3019ab5e)
- **The first send no longer fails while the archive's project lock files change.** Seeding the
  message-id floor now checks only the project's `messages` directory (3da242b5).
- **Recovery breaker fingerprints (br-oyget).**
  - On Unix the offline fingerprint covers the main file, `-journal`, `-wal`, `-shm` and the
    FrankenSQLite namespace members, so a change committed only to the WAL is a different state.
  - A file that changes while it is hashed is recorded as unreadable.

  (decec8d7, 14949069)
- **Archive Git maintenance (GH#356).**
  - A stale multi-pack index is rebuilt after a full `git fsck` instead of failing every cycle
    (Unix).
  - Git output larger than the pipe buffer no longer blocks until the 20-minute timeout.

  (94bdb7e6, 0d6b76e3, fee33a98)

- **Request cancellation reaches write admission (GH#353).**
  - The write barrier checks cancellation in 25 ms slices outside its mutex. Cancellation and panics
    release only the caller's own lease (1ba77e8f, follow-up 5db10843).
  - Every write tool path observes cancellation while waiting for admission: build slots, contacts,
    identity, macros, messaging, products and reservations (9a4b5a77, bf7afb26, 8885664a, f41ffe86,
    a1e9300f, d4052ded, 0d498343).
  - A cold pool finishes a real checkout before a writer is handed over. Optional read-activity touches
    no longer start a writer (6ddc8418, a6d04074, 043d9fd5).
  - Lazy-initializer waiters return to the pool when cancelled (a08d631e, 2198a042, 21153bbc).
  - Archive snapshot retirement happens outside the publication fence (85e98147).
  - Recorded runs: component tests only. The admission module passed 32 baseline / 40 candidate tests,
    the initializer gate 8, and the polling loop 6. In a held-owner check, the old gate stayed blocked
    for 500 ms while the new one cancelled in about 25 ms (21153bbc).
  - Not run: DbPool integration, the tools integration cases and any request-latency measurement.
    GH#353 stays open.
- **Initialization from an archive no longer fails with `Closed`.**
  - A first acquire that rebuilds a missing mailbox from its archive root keeps its own pool through
    promotion.
  - A failed promotion restores the whole sidecar family.
  - Recorded run: native 10/10 (f89fdbf5).
- **Recovery promotion refuses unsafe moves.**
  - It no longer falls back to a replacing rename when the no-replace operation is unsupported. No
    runtime run recorded (967258d7).
  - Windows also refuses a hard-linked primary. 2f22a9d3 records a note of 10/10 native Linux recovery
    tests, and Linux does not run the Windows branch (addc201f).
  - A parent replaced during the check, and an unreadable `search_index`, are refused. The commit says
    these paths were not run (38835749).
- **Reconstruction keeps more of the original mailbox.**
  - Salvage restores the source delivery ledger with its sequence numbers and the shared-mail
    visibility. Seven helper tests passed in a harness on canonical SQLite; the integration test was not
    run (200c2c75).
  - Retired and deregistered agents stay inactive when their marker is malformed. No run recorded
    (7368e57c, br-sgaee).
  - The candidate is vacuumed and checkpointed before promotion. A supplemental canonical-SQLite run
    shrank a fragmented file from 2,445,312 to 315,392 bytes (b171d207).
- **The v15 messages-table rebuild keeps the inbox-delivery cursor trigger.** It also refuses unknown or
  generated columns before any destructive DDL. Recorded run: DB native lane 4,607 of 4,610, with the
  three launch failures later passing after a fixture repair (066faf4e).

### Session-bound identity (GH#279, `MESSAGING_SESSION_IDENTITY=true`)

- **An evicted binding keeps its project restricted.**
  - A session holds at most 32 bindings. In v0.3.39, when a newer binding pushed out a project's last
    one, the session regained trusted-local authority there and could act as any of its agents.
  - That project now stays restricted (`restriction: "binding_evicted"`). A session remembers up to
    32 such projects.

  (142d0390, 4ccf8c91)
- **A binding matches only its own agent row** (project id, agent id and stored name) (160f32a5).
- **`macro_contact_handshake` checks both actors before it writes anything** (GH#335, 7a9b099d).

- **Every per-agent mail view applies the session restriction.**
  - Covered: inbox, mailbox, mailbox-with-commits, outbox and the four `views/*` resources. A bound
    session can no longer read another agent's mail through them.
  - Native tests blocked (7ef0446e).
- **Explicit registration no longer races.**
  - When the name was absent at preflight, `register_agent` creates a fresh row.
  - If another session created the name first, that row must authorize the caller before any update.
  - No run recorded (5116125a).

### MCP tools

- **`create_agent_identity` without `name_hint` redraws a taken name** instead of failing with
  `INVALID_ARGUMENT` (br-3gs9r, 0a143c72).
- **Replaying a reply needs the same options** (see the upgrade notes, df181a75).
- **Fixture LLM text is labelled.** With `MCP_AGENT_MAIL_LLM_STUB` (test mode only), summaries carry
  `llm_stub: true` (8f92d30e).

- **A committed send or reply can be retried during recovery.** Receipts are read through the live
  query-only lane without taking a writer lease, with the sender proof, fingerprint, expiry, attachment and
  duplicate-delivery checks unchanged (4c984bdf).
- **Accepted acknowledgements survive exhausted retries and cancelled replay.** An exhausted attempt stays
  queued instead of being abandoned, and a cancelled replay leaves its journal unchanged and resumes under a
  healthy request. Permanent errors stay final (3e5f4f1c, f928ccce).
- **An automatic handshake can no longer lift a recipient's block.** The current link is checked inside each
  transaction attempt, so a block committed while the handshake waits wins, with no approval notice or welcome
  delivery. An explicit approval from the recipient still lifts it (06482dbf).
- **Contact authorization refuses inactive participants.**
  - `request_contact` and `respond_contact` check both endpoints first in the tool, then again inside
    the transaction. Refusals are `AGENT_RETIRED` or `AGENT_DEREGISTERED`.
  - No run recorded (3a753b5c, 548a0b89).
- **Cross-project replies keep `reply_to` in the archive envelope.**
  - SQLite already stored the parent, but the Git copy omitted it.
  - The commit itself records no native run. The br-kp1in.69 close records 17/17 integration tests and
    46 of 46 HTTP/CLI/stdio probe checks passing (3f58bcb9).
- **Pool exhaustion keeps its classification** (`DATABASE_POOL_EXHAUSTED`). Recorded run: tools suite
  1,160/1,160 (fbaccb6a).

### Air Traffic Control (ATC)

- **Automatic reservation releases need current authority.**
  - A release runs only when it matches a retained release proposal for the same agent.
  - A release is withdrawn when a population refresh removed the agent or saw newer activity.
  - The release notice is withdrawn with it.

  (cb751de0, 4d2335c7, 04e41644, cadee9d9)
- **Stale activity no longer revives a dead agent** (88071622), and a lock-order deadlock between
  outcome feedback and the tick is fixed (af78e951).

- **Long-lived ATC state is bounded (br-kp1in.44).**
  - Session detail: 1,024 agents and 4,096 threads, plus a bounded participation graph (260fd481; 25
    harness tests).
  - Operator cooldowns: 4,096. Executor registrations: 1,024 projects (80f896c2; 6 harness tests).
  - Tracked identities follow `AM_ATC_POPULATION_LIMIT`, and reservation outcomes: 4,096 (89a67bc0; 8
    native outcome tests).
  - A project's conflict graph is retired once its last conflict resolves (2390e047). Four component
    checks passed, and the old code kept 4,097 graphs for one active project.
- **Learning writes are validated and atomic (br-kp1in.50).**
  - Appends and outcome updates are size-checked before any durable write (2a318695).
  - Server writes go through atomic validated APIs, and rejection logs no longer include row content
    (a03883ff).
  - ACK precedence is decided inside the transaction (7ba1964a).
  - Those three commits ran no tests. The br-kp1in.50 close records native lifecycle and reopen tests
    passing. 2516ebad fixes the tests' observers.
- **Denied reservations feed deadlock detection, and outcomes are scoped by project and agent** (d06682b6;
  no run recorded).

### `am robot`, `am doctor` and the pre-commit guard

- **`am robot overview` counts project-mailbox mail from viewer populations** instead of expanding
  every message to every agent. Commit figure: SQL VM steps 1,546,430 → 57,171 on a 33-project
  fixture, not CLI latency (GH#274, 29bc08f5, 88ba60ba, 5e178010).
- **Pre-commit guard: a release from another database generation no longer hides a live reservation**
  (see the upgrade notes, 55ba1c90).
- **`am doctor fix` config repairs work on the file as it is now.**
  - The MCP URL and bearer-token fixers rewrite the config under the doctor's file lock, and keep
    unrelated edits.
  - They find project-scoped entries in `~/.claude.json`.
  - They refuse a file that changes during the rewrite, and refuse to write a literal credential
    that Git tracks or `.gitignore` does not cover.

  (5016e151, 56e6dfed, 758dea0c, c569fbd0, b90126e4)
- **`am doctor undo` no longer overwrites later edits after a crash.** It restores an interrupted
  action only when the live file matches the planned replacement, and keeps an existing empty file
  whose backup is missing (2eb5e527, 03b84ea8).

- **Reading a message or thread through the server.**
  - `am robot message`, `am robot thread` and `am thread` accept `--server`. The server answers with a
    versioned context envelope from one read snapshot (`context=true`). It refuses more than 10,000
    messages or receipts, 1,000 displayed messages or 4 MiB rather than truncating.
  - `am robot search` adds `--limit` (1–1000, default 20) and `--cursor`.
  - Recorded runs: harness tests on canonical SQLite only (161d6db1).
- **Reservation reads from a running v0.3.39 server are complete (GH#368).**
  - Against a v0.3.39 server, `--server` now reads one explicit 250-row page, and accepts only a short
    page as complete (b6c94d95). Against a real v0.3.39 server, the old reader missed 27 of 249 leases;
    the new path returned all of them.
  - Client clock skew can no longer hide server-active leases (282404e2; no run recorded).
  - GH#368 stays open.
- **`am robot agents`: contact health evidence comes from one snapshot.** Two grouped queries replace a
  per-delivery probe. A canonical-SQLite probe matched the old results 16/16 (c9f63d35, br-bdo5g).
- **Pre-commit guard: an admitted commit can be pushed after a later lease (GH#364).**
  - With `--prepush`, a post-commit hook fully checks the commit and records a signed admission.
  - Pre-push then skips only admitted objects.
  - Bypass, warn mode and incomplete scans never admit.
  - No run recorded (c937e0eb). GH#364 stays open.
- **`am doctor` compares bearer tokens in constant time.** Recorded run: 536/536 in the CLI doctor
  batch (cbe99cad).
- **`am doctor` version probes are bounded.** The `--version` probes share a deadline and a 1 MiB output
  cap, and no reader threads are left behind (merge 10f511c6).
- **`am legacy import` no longer echoes a rejected `DATABASE_URL`.** The error is a fixed sentence, so
  passwords and tokens in the URL stay out of it. 2f22a9d3 records a note of 66/66 native legacy tests
  (4c1e44b7).

### Search

- **Hybrid results are fused by rank.** In builds with the default `hybrid` feature (not the
  `portable` release binaries):
  - Lexical and semantic hits are combined with reciprocal rank fusion before the result limit.
  - A repeated hit keeps its best rank.
  - The semantic index refills message history after a restart.

  (4bd5a633, b5930362, 538dd884)
- **Fewer cached search answers.** The five-minute result cache now serves only Tantivy-backed
  searches that check the live lexical revision. Writes by another process, such as an agent
  description edit, show up at once (38c5d30e).

### Terminal UI

- **The agent-list poller no longer pins a CPU (br-bdo5g).** It evaluated two correlated subqueries
  per recipient row of the 30-day window, and one TUI sat at about 99% CPU for 16 days. Commit figure:
  137 ms against 1,912 ms at 16,000 rows (afaf2f96).
- **Idle polling no longer re-reads the whole mailbox every cycle** when the mailbox has retired agents
  (GH#354, 32e91b5b).

- **The Search screen's render cache is bounded.** The limits are 8 MiB in total, 2 MiB per entry and
  512 entries. No test run recorded (754e5a82, br-kp1in.44).

### Web UI

- **Project pages separate retired agents** into a collapsed "Retired agents" section (GH#358,
  5db87e3e).
- **Mermaid and the Inter font carry SRI.** Inter comes from `@fontsource/inter` 5.3.0 on jsDelivr
  instead of the Google Fonts stylesheet (br-kp1in.43, 6c6685f5).
- The footer shows the current year, and the refresh icon keeps spinning (d6aa0fcc).

### Share export (`am share`) and `am archive save`

- **Project-mailbox mail survives snapshots (GH#282).**
  - v0.3.39 snapshots left out `project_mailbox_deliveries` and `project_mailbox_receipts`.
  - `standard` exports keep the delivery and remove every per-agent receipt row, `strict` removes the
    deliveries too, and `am archive save` keeps both.
  - `--project` exports keep `project:<slug>` routing.

  (88e6e77e, e57b9186, 5075909d, c3b0346f)
- **`am archive save` keeps reply metadata** (`messages.archive_metadata_json`). Published exports
  clear it (e4c43cf5).
- **Snapshots no longer drop or merge rows.** Negative ids were skipped, and a duplicate key kept one
  row silently (e8431a1b).
- **Remote URLs lose query strings and fragments** in `manifest.json` and `HOW_TO_DEPLOY.md`, so a
  signed credential such as `?X-Amz-Signature=...` is no longer published (d43cfab8).
- **Registration-token removal is verified** after scrubbing, and the export is refused if any token
  remains (11adc358).
- **Blank and ambiguous `--project` values are errors** (see the upgrade notes, 5c43a291).

- **Passphrase decryption works with official `age` (br-kp1in.48).**
  - v0.3.39 ran `age -d -p` and piped the passphrase on stdin. That fails with the official `age` CLI,
    which reads the passphrase from the terminal, so `am share decrypt --passphrase` could not decrypt.
  - Decryption now runs in process (c2833b43, merge 10f511c6). `scripts/e2e_share.sh` covers it with the
    real `age` (b71eb5cb).
  - The br-kp1in.48 close records real `age` round trips passing.
- **Crypto outputs are published without replacing a concurrent file (br-kp1in.49).**
  - Encrypt, decrypt and sign use no-replace publication (629d9acf).
  - On Linux, directories are synced through readable handles (8e1118ed). A native primitive probe
    reproduced the old EBADF.
  - br-kp1in.49 is blocked, waiting for a native Windows run.
- **`am archive save` hands off its private snapshot safely.**
  - It excludes the selected database's own coordination files.
  - It survives a rebuilt snapshot whose inode changed.
  - Recorded run: CLI batch 536/536 (7edb0da8).

### Server startup

- **A missing mailbox directory no longer gets recovery advice.** A fresh install, a wrong
  `STORAGE_ROOT` or an unmounted volume used to produce "Mode: corrupt" and "run am doctor repair"
  (br-xvxwr, 36acde4b).
- **Startup recovery artifacts never overwrite one another.** They are published with atomic
  no-replace moves (26eb803a).

- **Startup skips a redundant full mailbox verdict.**
  - After the admitted integrity check passes, startup checks archive drift directly.
  - It no longer writes and removes an archive writability probe.
  - No run recorded (63680407, br-asldx; see Known issues).

### Installer and self-update

- **Signed manifests are bound to the requested release** (see the upgrade notes, br-8tszv,
  d8006a7d).
- **`install.ps1` completes on Windows again (GH#352).** Every install with the v0.3.39-era script
  failed with "Parameter set cannot be resolved using the specified named parameters". The fixed
  script recovers from the leftover transaction journal, and the staged `--version` probe waits 15 s
  instead of 3. The one-liners fetch the installers from `main`, so this already reaches users
  (7ec5abfc).
- **`install.sh` resolves "latest" from one-line GitHub API JSON** (90c7f282).
- The README lists the installer prerequisites (`minisign`, and `xz` on minimal Linux images)
  (GH#352, 0c747cd4), and corrects the registration-proof format, overseer storage, release-binary
  search tier and the `WORKTREES_ENABLED` row (br-4meup, f7b44878).

### `am setup`

- **OMP (Oh My Pi) setup sees every MCP provider.**
  - Setup status and self-heal include providers from configured OMP extensions (2162c579) and from
    installed user and project plugins (28a1665e).
  - Recorded runs: 224 setup tests (2162c579), and 234 setup tests plus 8 new ones (28a1665e). The final
    source's reruns are not recorded.
  - br-17tyc stays in progress.
- **TOML merge refusals no longer echo a bearer token.** They report a category and a byte span. The
  new test was not run (de6c868b).

### Long-running memory (br-kp1in.44)

- **The global identifier interner is bounded.**
  - Before, it kept every distinct lookup key, including misses, for the life of the daemon.
  - It now holds at most 16,384 entries and 8 MiB, with a 16 KiB limit per value.
  - Recorded run: native core interner suite 42/42, before the final lint edits (d304ddb4).
- Related bounds: the ATC state and Search screen cache bullets above.
- None of these commits measures daemon RSS. br-kp1in.44 stays open.

### Dependencies

- **Security updates.** `cargo audit` on the previous lockfile reported 19 vulnerabilities; this clears
  15 (69fefaeb).
  - **Lockfile bumps:** rustls 0.23.46, rustls-webpki 0.103.16, webpki-roots 1.0.11, ammonia 4.2.4,
    pulldown-cmark 0.13.6, ctutils 0.4.7, libz-sys 1.1.31, zstd-sys 2.1.2 and franken-agent-detection
    0.3.10.
  - **zip 8.6.0 → 9.1.3.** zip 9 makes entry names fallible:
    - `am archive` verification fails on an undecodable name;
    - the Windows self-update extractor reports one as a zip entry error.
  - **Still reported:** zstd 0.13, zstd-safe 7 and lru 0.16, which come in through tantivy.
  - No test run recorded. The test build was fixed for zip 9 in aa4ac0d5.
- **New crates:** `age` 0.11.3 (armor feature only), `rpassword` 7.4.0 and `zeroize` 1.9 (c2833b43,
  merge 10f511c6).
- **FrankenSQLite stays at 0.4.10.** The FrankenSQLite release that fixes #457 and #492 isn't published, so
  neither fix is in this release (see Known issues).

### Source tree only (not in the `am` binary)

- **`scripts/check_backup_health.py --database <path>`** reports backup readiness as one JSON object
  (`am.backup-health.v1`) without opening the database with SQLite (bd16d719).
- `scripts/reclaim_backup_staging.py` runs on macOS (bfa280b1).
- `scripts/idle_cpu_probe.py` and `docs/IDLE_CPU_REGRESSION.md` measure idle CPU (GH#354, 87bc112b).

- **Release smoke.**
  - Keeps error payloads and per-call timings (3eb42e2a).
  - Judges quiet convergence from committed archive contents instead of message counts (a68a13f4,
    3ffffa40). Recorded runs: suites of 40 and 50 tests. 3ffffa40 shows four false positives in the old
    observer.
  - Adds an optional three-project swarm (fe8ed321).
- **CI.**
  - `issue353-native.yml` and `scripts/ci/qualify_issue353.py` run an A/B for GH#353 natively (8c80b6f3,
    1f15538f, 587306d4).
  - `archive-fsync-matrix.yml` gains Windows checkpoint jobs (e460081d, 52ea1edb). 52ea1edb records that
    repository Actions is disabled.
- **Test fixtures and isolation.** 2516ebad, 08d4a9b2, d1c95470, 48440b09, 65852eb8 and bfcd0412, plus
  fb5f4b3c, which gives the stdio e2e suite its own `STORAGE_ROOT` so it can no longer write to a live
  mailbox.
- **Evidence and planning docs.**
  - `docs/evidence/gh353/*`: d2c0a914, 8f76f049, e0272f69, ed6759a2, 0199ffca, 6bbadb7a.
  - `docs/evidence/gh369/*`: cc7468b2.
  - `docs/planning/BRIDGE_PLAN_2026-09-01.md`: bf463b8a, 2b915f8a, 9ff9dc12, 2f22a9d3.
  - 5c79606c is a preservation snapshot of a local draft. Its share, ATC and documentation code reached
    `main` through merge 10f511c6.
- **Build and lint.** These commits change no behavior.
  - **Main-only breaks, fixed:**
    - macOS darwin targets stopped compiling after c1f13e10, fixed in c4d46e5c, which records a passing
      `cargo check` on macOS;
    - release builds lacked `git2` after ed7ad0e8, fixed in 8fa6bea3;
    - `am serve-http` panicked at startup on a resource-route collision from 48026fe6, fixed in 549f9aba,
      which records HTTP and stdio startup with 45 tools and 25 templates.
  - **Test-target compiles:** d2982cc5, aa4ac0d5.
  - **Clippy, fmt and docs:** a7b92f27, 8acce6bc, ba8b20c2, 260ccc7a, cd8b4472, 3259c0ef, d3d00a2e,
    9da9da51, cca2efaf, 8820c3fb, 78326ac5, 19c3f21e, 5ec96724.
  - **Build configuration:** `.rchignore` (23fe3dce), Cargo checksum freshness (08df64b1) and Cargo.toml
    comments (71642ccf).

**Test record for this release run (added 2026-11-01).** The v0.3.40 release notes give
`cargo nextest run --workspace` at 5ec96724 as 20,677 run, 20,644 passed, 32 failed, 1 timed out,
54 skipped. Some of the passing tests returned early without running their bodies. Counted that way:
20,644 passed (≤20,633 ran; ≥10 returned early: 6 child entries, 2 opt-ins never set, 2
host-condition skips). 1 more passed only in non-strict mode: `native_share_archive_transport_gate`,
whose adapter failed because age was missing (`AM_E2E_SHARE_ARCHIVE_REQUIRE_PASS` unset).

- The 2 opt-ins: `libgit2_index_race_immunity` (`AM_C8_RUN=1`) and `scenario_b_synthetic_racer`
  (`AM_TEST_GIT_251=1`).
- The 2 host-condition skips: `run_share_export_reports_encrypted_archive_as_final_output` (no `age`)
  and `handle_bench_quick_mode_uses_default_warmup_runs_and_writes_report` (no `am` on the PATH).
- Not proven either way: 3 llm tests (`choose_best_model_returns_string`,
  `choose_best_model_passthrough_qualified_name`,
  `complete_system_user_requests_the_configured_default_model`) return early only when every
  candidate provider has an API key set, and the run didn't record whether that was the case.
- br-qpacg tracks the test environment: `age` and `am` were missing, and the `AM_E2E_*_REQUIRE_PASS`
  switches were not set.

## v0.3.39 — 2026-10-13 [Release]

Changes after the [v0.3.38 tag](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/tree/v0.3.38).

### Upgrade notes

- **Schema v31 → v33.** The first v0.3.39 server start migrates the mailbox. As usual, stop
  every running `am` process (server, TUI, CLI) before you start the new binary on the same
  mailbox. v32 adds a cleanup trigger for the two new project-mailbox tables. v33 rebuilds
  `inbox_delivery_events` in one transaction and keeps every event's sequence number and the
  sequence high-water mark, so an issued `fetch_inbox_events` cursor is never reused. If any
  table, index, trigger or view that mentions `inbox_delivery_events` is not part of the
  shipped schema, v33 fails with `project event migration refuses unsupported <type> <name>`
  before changing anything; remove such objects first (60bbd0e1, 94b81c09).
- **`INTEGRITY_CHECK_ON_STARTUP=false` no longer turns the integrity guard off.** It skips
  only the startup probe; periodic checks, automatic backups and database maintenance keep
  running. The new `INTEGRITY_GUARD_ENABLED=false` turns the whole guard off (`health_check`
  then reports integrity as yellow), and the new `INTEGRITY_QUICK_CHECK_INTERVAL_SECONDS`
  (default 300, minimum 1) sets the quick-check interval (59afbb47).
- **`am file_reservations reserve` is exclusive by default.** It took a shared lock, which
  the pre-commit guard and `am file_reservations conflicts` do not act on. Pass `--shared`
  for a shared lock (bc75fe5c).
- **Re-reserving a held path no longer stacks the TTL.** `file_reservation_paths` ends the
  lease at the later of its current expiry and now + `ttl_seconds`; use
  `renew_file_reservations` to extend a lease (72be18c5).
- **Reinstall the pre-commit guard to get the hook fixes.** The hook is a script written into
  the repository by `am guard install` and the `install_precommit_guard` tool. Upgrading `am`
  does not rewrite it, and `am doctor fix` installs it only where a hook is missing. Run
  `am guard install <project> <repo>` again in each guarded repository.
- **Sender tokens the CLI saved earlier are not found.** Tokens are now filed under the
  project slug and the lower-cased agent name; an older record is read only if it was saved
  under a slug and an all-lower-case name. Until then `am mail send` sends unverified, or is
  refused under the fail-closed send profile. Pass the token (`--sender-token-file` or
  `AGENT_MAIL_SENDER_TOKEN`), or run `am agents register` or `am macros start-session`; those
  two rotate the agent's registration token, so a session still sending the old one gets
  `SENDER_TOKEN_MISMATCH` (ce040055).
- **Reset and restore stop a running server.** `am clear-and-reset-everything` and
  `am archive restore`, with `--force` too, stop or terminate the Agent Mail processes that
  hold the mailbox. They used to fail with `Resource is temporarily busy` (8dbc542a).
- **Downgrading.** v32 and v33 have no down step. v0.3.38's newer-schema gate does not refuse
  a migrated mailbox (`PRAGMA user_version` is 1 in both versions, and its migration runner
  ignores ledger entries it does not know), and v0.3.38 has no code for project mail; restore
  a pre-upgrade backup to return to the v31 schema. On Unix, v0.3.39 writes version 2
  records (`AMBACK02`) to `<database>.automatic-backup-state`; v0.3.37 and v0.3.38 refuse
  them (`automatic backup journal uses an unsupported version`) and start no automatic
  backup on that mailbox (2825b8df).
- **Changed answers that scripts may notice.**
  - `search_messages` results have no `bcc` field (c636c679).
  - `fetch_inbox_events`, `get_message_delivery_receipt`, `mark_message_read`,
    `acknowledge_message`, `summarize_thread` and `products_link` answer `NOT_FOUND` for an
    unknown project key; for an unknown absolute path they created the project (06e82379).
  - `am share verify --public-key <key>` fails for an unsigned bundle, and `am share update`
    refuses a manifest's `archive` preset without `--scrub-preset` (66564551, 439816fe).
  - `FILE_RESERVATIONS_ENFORCEMENT_ENABLED` turns the guard (`am guard check` and a
    reinstalled hook) off only for `0`, `false`, `f`, `no` or `n`, in any case; anything
    else, even an empty value, leaves it on (291c9119).
  - Without flags, `am service install` uses the configured `HTTP_HOST` and `HTTP_PORT`, and
    `am setup run` / `am setup status` also the configured `HTTP_PATH`; they assumed
    `127.0.0.1:8765` and `/mcp/` (a0616bca).
  - `health_check` reports `health_level` at least yellow when a retention byte alarm is
    raised or the retention inventory cannot be read (230d40c3).

### Startup with a small or full temp directory (GH#347, br-zsdxp, br-txx8u)

On v0.3.38 a tmpfs temp directory that the health-probe copy of the mailbox only just fit
into killed the server with SIGBUS (exit 135), and a full or over-quota temp directory was
read as mailbox damage.

- **Staging is sized by the mailbox before anything is copied.** A temp directory with too
  little free space hands staging to `<storage_root>/diagnostics/staging` when that has room,
  and every health-probe staging call refuses a copy that does not fit with a "no space left
  on device" error. Engine-side cause: Dicklesworthstone/frankensqlite#506 (53e203f9).
- **A temp directory that refuses a write is a host fault, not mailbox damage.** Before any
  probe, startup writes and syncs a 1 MiB file there. If that fails, staging moves to
  `<storage_root>/diagnostics/staging` (mode 0700) and startup warns; if neither works,
  startup fails and says that no repair or archive reconstruction was attempted (b89a5da7).
- **`ENOSPC`, `EDQUOT` and `EROFS` never become a repair verdict.** Doctor and startup probes
  return a host-storage error where they answered Repair or Reconstruct, a probe that fails
  with any other I/O error no longer authorizes recovery, and the recovery breaker does not
  count a recovery that failed on storage exhaustion (b89a5da7, 67984b08).

### Project-addressed shared mailboxes (GH#282, br-vsj5s)

- `send_message` / `reply_message` accept `project:<slug>` (or `project:<human_key>`) in `to`
  or `cc` to address the sender's own project mailbox. The message is stored once with one
  `project_mailbox_deliveries` row; nothing is fanned out per agent, so `broadcast=true`
  stays rejected (60bbd0e1).
- Every other non-retired agent of the project that was registered when the message was sent
  sees it in `fetch_inbox`, `resource://inbox/...` and the robot/CLI inbox views with
  `"via": "project"`. Agents with `contact_policy=block_all` opt out, and a direct delivery
  to the same agent takes precedence (1639d804, a2e74005).
- Read and acknowledgement state is per agent (`project_mailbox_receipts`) and written only
  by the caller's own `fetch_inbox`, `mark_message_read`, `acknowledge_message` or
  `mark_all_read`. `get_message_delivery_receipt` reports each visible agent's state under
  `project_mailbox`, and `fetch_inbox_events` / `am inbox-events` include the delivery
  (`kind: "project"`) under each agent's single cursor (60bbd0e1).
- Retention prunes a project message only after every agent that can see it has read (and,
  when required, acknowledged) it, and archive reconstruction restores the delivery from the
  envelope's `project:<slug>` address (b4408258). The acknowledgement scan (`ACK_TTL_ENABLED`,
  off by default) and `am robot overview` cover project mail (23d1e35c, 59194ae1, d8cf5b9a).

### Opt-in session-bound agent identity (GH#279, br-30nk1)

- `MESSAGING_SESSION_IDENTITY=true` (off by default, read at server start, experimental) lets
  an MCP session act as the identities it established without a registration token in the
  transcript. Over Streamable HTTP, `initialize` then returns an `Mcp-Session-Id`; requests
  that send it back share the session, `DELETE` ends it, and a session is tied to the
  authorization it was created under (60bbd0e1, eed5ba46, 62cb9a42).
- `create_agent_identity` (and a `register_agent` that creates its agent) binds the identity.
  A bound sender is verified without `sender_token` (`"sender_verification": "session"`),
  also under the fail-closed send profile.
- A session that holds an identity in a project cannot act as another agent of that project
  (`SESSION_IDENTITY_MISMATCH`) in mail, reservation, contact, build-slot and
  `fetch_inbox_product` calls, unless a send or reply carries that agent's own `sender_token`.
  Sessions without an identity keep the trusted-local behavior (b56b6573, 21ae24b8).
- Sessions live in server memory: a restart ends every binding, an idle session expires
  after 24 hours, and at most 4,096 are kept. A cancelled request, or a database outage that
  prevents the identity check, fails closed for a bound session (eee9dff4, de54d058).

### Integrity guard, backups and retained recovery files

- **Never-written orphan pages no longer keep the guard red (GH#291, 60e89d17).**
  A mailbox whose only integrity finding is a block of pages that nothing references and
  nothing ever wrote no longer keeps the integrity guard red. Until now any result with more
  than 16 `never used` rows was treated as page loss (GH#247), so a mailbox carrying such a
  block failed every hourly full check, health reported `integrity_check: red`, and verified
  backups and archive reconciliation stayed suspended although every table and index was
  intact.
  - The canonical second opinion now checks the claim against the bytes of a private copy: every
    reported page must be zero-filled in the main database file and in every WAL frame that names it.
    A proven set is accepted at any size. Anything else keeps the GH#247 row-count rule: stranded
    b-tree pages produce the same rows but hold content, and are still rejected.
  - The acceptance applies to the live-mailbox reconcile (startup, quick and full cycles) and to the
    verified-snapshot check. Recovery-candidate and promotion checks are unchanged. Nothing repairs
    the live database: the pages stay until a `VACUUM`-class rewrite drops them. Backups are
    `VACUUM INTO` exports and do not carry them.
  - `health_check` reports the finding as a non-critical yellow `integrity_check` verdict with the
    page count, `am robot health` names it on the passing integrity probe, and
    `IntegrityMetrics` gains `never_written_orphan_pages`.
  - A full check that the canonical second opinion accepts (this class, the `COLLATE NOCASE`
    index-order false positive, or a schema-only mailbox) now records a passed full-check outcome.
    Previously the primary engine's failed outcome stayed stored, so the guard re-ran the full check
    every cycle, skipped archive-drift and maintenance work, and health stayed red after an accepted
    check.
  - The engine-side cause, a file extended by pages that are never linked in, is not fixed here;
    GH#291 stays open for it.
- **The guard reports its schedule.** Metrics and `health_check` publish when the first
  background check is due. Until a full check has completed, integrity health is yellow and
  states the configuration and the schedule (59afbb47).
- **Verified restore points are refreshed on their own hourly deadline**, which ordinary
  backups could postpone without limit; the deadline survives a restart (f22fc729, 2825b8df).
- **Health counts retained recovery files it did not see before:** numbered corruption
  quarantines (`<database>.corruptN`, which `am doctor reclaim` can move) and the staging
  directories that automatic backups left beside the database. `health_check` adds
  `retention.resident_attention` and a `retention` entry in `health_level_contributors`. The
  resident alarm needs both `DOCTOR_RETENTION_ALERT_BYTES` (default 5 GiB; `0` disables the
  byte alarms) and 20 times the live database size. Nothing is moved or deleted
  automatically (8c678b2a, 5734754b, 230d40c3, a413ddb5).
- **Source tree only (not in the `am` binary), Linux: `scripts/reclaim_backup_staging.py`**
  moves retained automatic-backup staging directories, and with `--rotated-backups` surplus
  `<db>.bak.<YYYYMMDD_HHMMSS>` files, into `<storage_root>/doctor/reclaimable`. It previews by
  default and deletes nothing (1149b2f4, 2de7c8a6, ea465328).

### Archive reconciliation and background workers

- **ATC withdraws an automatic reservation release when the agent has been active since it
  was proposed.** A queued release is kept only with activity evidence no newer than its
  proposal; newer activity revokes it and the legacy action counted for it. Completed
  outcome notices are unchanged (d7617255).

- **Deferred archive repairs are retried** from a bounded queue (1,024 ids) with backoff of
  up to 60 seconds, and the reconciler's scan positions and retry debt survive a restart in
  `.am-message-reconcile-<hash>.json` beside the database (0fd94ad4, 27759f60, 1e721b50).
- **Stopped workers recover.** Active reservation repair restarts itself after a panic or an
  unexpected return, and the acknowledgement scan retries a failed database open. Both used
  to stay down until the server restarted (3c5f7681, ee45ff28, d9913e8d, 823b462c).
- **Not fixed in this release:** after a 60-agent swarm run the archive still does not
  converge to the database without client reads (br-kp1in.35).

### Throughput under load (br-9bwnb, br-v0ucm, br-qbhs0)

- **Reservation artifacts are written outside the archive publication fence.** They are
  written and synced under `.tmp-*` names, and the process-wide fence is held only to rename
  them into place. Commit-message figures for the release-smoke 60-agent swarm phase (not
  re-run): reservation p50 4.6-4.9 s against 12.5-13.2 s, p99 14.6 s against 22.3-24.1 s. The
  p99 is still over the 5 s bound, so GH#345 stays open (f01409e4).
- **An over-limit WAL is truncated under continuous load.** When a commit's passive
  checkpoint is refused and the WAL exceeds `journal_size_limit` (at least 1 MiB), the commit
  holds new pool checkouts and retries a truncating checkpoint for up to 250 ms (51a13107).
- **Timeout replies carry `archive_fence_wait_ms` and `archive_fence_holder`**, and say
  `stage=archive_publication_fence` when the oldest fence wait in the server is 2 s or more
  and no monitored stage's p99 exceeds the deadline (101af9ee).

### MCP tools

- **`macro_prepare_thread` keeps a running agent's token.** It called `register_agent`, which
  rotates the token, so the agent's next verified send got `SENDER_TOKEN_MISMATCH`. An agent
  that already has a token keeps it, and `agent.registration_token` is then `null` (caf18421).
- **`search_messages` no longer returns BCC lists**; search has no viewer identity to apply
  the sender-only rule. Results from the SQL plan (for example `ranking="recency"`) now carry
  their `to` and `cc` recipients (c636c679).
- **`summarize_thread` reads a single thread whole** unless `per_thread_limit` is given; it
  summarized the newest 50 messages. `reply_message` accepts `to: null`.
  `macro_contact_handshake` reports a half-given welcome in `welcome_skipped_reason` and, with
  `register_if_missing=false`, no longer creates its source project (4765d0a9, 06e82379).
- **`force_release_file_reservation`** writes the previous holder's `.signal` file, and
  `cleanup_pane_identities` accepts a project slug (425633c8).
- **`search_messages_product`** requires its project filter to name an existing project
  (`NOT_FOUND` otherwise) that is linked to the product (`INVALID_ARGUMENT` otherwise); it
  returned an unlinked project's messages (18c1bd05).
- **Numeric thread ids include the seed's own thread** in `resource://thread/{id}`,
  `summarize_thread` and the web thread view (6eef3ac4).
- **LLM-backed summaries (`LLM_ENABLED=true`).** Bare `deepseek*` and `grok*` models go to the
  DeepSeek and xAI APIs, OpenAI requests send `max_completion_tokens`, and a truncated,
  refused, tool-calling, empty or error-envelope reply is an error (427ccad1, 3f9f5b70).

### Reset and restore stop the running server instead of failing busy

- `am clear-and-reset-everything` and `am archive restore` find the Agent Mail processes
  holding the mailbox activity locks and stop them. A systemd unit (the `agent-mail.service`
  user unit, or any unit whose main process is the holder) or the `com.agent-mail`
  LaunchAgent is stopped through its manager and started again once the command has released
  the locks, on success and on failure alike. Any other holder (a terminal `am`, a stdio MCP
  server) gets SIGTERM, then SIGKILL after 10 seconds, and is reported as not restarted
  (8dbc542a).
- Interactive runs list the processes that will be stopped and ask every question before
  stopping anything; with `--force` nothing is asked.

### CLI and doctor

- `am agents reap` skips deregistered agents instead of aborting the whole run on the first
  one. The summary and the JSON output report them as `skipped_deregistered_count`
  (GH#348, 23e1ae0b).
- **`am mail reply` proves its sender** with `--sender-token`, `--sender-token-file`,
  `AGENT_MAIL_SENDER_TOKEN` or the saved token, as `am mail send` does. `am check-inbox`,
  `am mark-all-read` and `am inbox-events` resolve host, port and token like `am mail`; they
  used `127.0.0.1:8765` and a token from the process environment only (45883e8a, bc75fe5c).
- **Offline commands follow the tools' rules.** `am agents create` goes through
  `create_agent_identity`, so a registration token is minted and saved and the identity is
  archived. `am contacts request` no longer turns a block back into a pending request, and
  `am contacts respond` for a missing request is an error (2ce612fa, 45883e8a).
- **`am am-run` with build slots disabled (`WORKTREES_ENABLED=false`, the default) writes no
  lease**; it left an exclusive one for its whole TTL. It warns that the run has no slot
  lease or conflict check, and `--block-on-conflicts` still has no effect there (45883e8a).
- **Smaller fixes.** `am mail read` takes the mailbox-ownership guard.
  `am projects adopt --dry-run --apply` is a usage error. `am mail inbox --json` carries
  `topic` on every path. `am setup run` warns when it skips the Claude Code hooks because
  `AGENT_MAIL_AGENT` is unset. A saved sender token is found by project slug or path
  (bc75fe5c, 02eaadcc, e99f5f69, ce040055).
- **`am doctor fix` no longer rewrites OMP's read-only compatibility files:** the
  project-root `.mcp.json` (for every tool that lists it) and `mcp.json`, and the `.mcp.json`
  files beside OMP's project and active-profile configs (861e7376).
- **`--format` help states the real fallback:** `table` whether or not stdout is a terminal,
  so pass `--json` when piping. `am mail send` still prints JSON by default (00f9a82a).
- **`am legacy import` never overwrites.** The source snapshot is migrated and checked in a
  private workspace before an atomic no-replace rename publishes it (f6331d44).

### `am robot`

- `am robot overview` skips settled acknowledgement history: it seeks through the
  `(ack_ts, message_id)` index past message ranges with no pending recipients instead of
  paging through them (GH#274, a9cb9a02). GH#274 stays open; the measurements behind this
  change are SQL-plan counts, not end-to-end latency.

- **`inbox` ranks more than the newest `--limit` rows:** the unread and
  acknowledgement-overdue mail the server returns, up to 1,000 of each (5aa609e6).
- **Flags do what their help says.** `reservations --conflicts` keeps the expiring leases,
  `navigate` honors `AGENT_MAIL_PROJECT`, `search --importance` accepts a comma list on the
  local path, and a blank `atc --stratum` filters nothing (5aa609e6, 720fa63d).
- **More in the output.** `thread` reports `message_count` for the whole thread, `position`
  and `omitted_older`; `contacts` lists incoming cross-project requests; `handoff` counts
  every stale bead; `attachments` rows carry `name` and `storage` (b1772234, 3d41dda3,
  cee002a7, 21c30164).

### Pre-commit guard

The first five bullets are hook fixes: reinstall the guard to get them (see the upgrade notes).

- **Bracketed file names block commits.** A reservation of `app/[slug]/page.tsx` never
  blocked a commit of that file, because `[slug]` was read only as a character class
  (7144093c).
- **A custom `STORAGE_ROOT` is honored.** The hook read it from the commit shell only, so with
  a root configured in `config.env` it found no archive and allowed every commit. An archive
  whose `project.json` is missing or unreadable is now enforced (291c9119).
- **Monorepo projects are checked against the right paths:** staged paths are re-anchored to
  the project root recorded in the archive's `project.json` (daef041a).
- **A released reservation stops blocking after a mailbox rebuild** (GH#299, f36979d5).
- **Smaller hook fixes.** `AGENT_MAIL_GUARD_MODE` is trimmed and lower-cased (`Warn` used to
  block). Chained hooks get git's arguments, so a moved `pre-push` hook such as git-lfs no
  longer fails every push (5f6cb3b9, efc34abe).
- **Install and uninstall keep the user's files.** Reinstalling moves a hook written after
  the first install to `hooks.d/<hook>/50-preserved-<hook>`. A legacy single-file Agent Mail
  guard is replaced, not chained. Uninstall removes a `<hook>.cmd` or `<hook>.ps1` shim only
  when its content is what install writes (4d8d169a, 1b2fefca, 4061570f).
- **`am guard status` reports a hook as installed only while its plugin can run** (beb1fbcc).
- **`am guard check` finds the project from a subdirectory.** With no reservation archive it
  says that nothing was checked, where it printed "No file reservation conflicts detected."
  It needs `AGENT_NAME` only for paths under an exclusive reservation (8d0820d2, e7887892).

### Share export (`am share`)

- **No git remote credentials.** The recorded origin URL loses its `user[:password]@` part,
  which used to be published in `manifest.json` and `HOW_TO_DEPLOY.md` (e7d18313).
- **No registration tokens.** `am share export` and `am share update` clear every agent's
  registration token under every scrub preset; with `--scrub-preset archive` they published
  them. `am archive save` with its default `archive` preset still keeps them (984caf29).
- **No plaintext ZIP beside an encrypted export.** With `--age-recipient`, only the `.age`
  file is moved into place (e5362c74).
- **More is scrubbed.** The `standard` and `strict` presets redact pasted secret assignments
  such as `HTTP_BEARER_TOKEN=...` (a name ending in `secret`, `token`, `password`, `passwd` or
  an API, private or access key, with a value of 16 or more characters), and the paths of
  the projects a `--project` export leaves out. `standard` deletes `inbox_stats`. An absolute
  attachment path is recorded as its file name only, and undecodable attachment metadata is
  cleared (`strict`) or refused (`standard`) (668dcd2c, 15fbbc60, d3d6f7e2, 087b9838,
  8a5d842c, 04e4a7f9).
- **The signed manifest hashes the files the export wrote**, in a `files` map of SHA-256
  hashes for every bundle file except the manifest, its signature and the hosting files
  `_headers`, `_redirects` and `.nojekyll`. `am share verify` fails on a missing or altered
  listed file; a swapped `viewer/index.html` used to verify (5298f706).
- **The exported viewer ships its controller script** (GH#346). The export left out
  `viewer.js`. DOMPurify goes from 3.0.8 to 3.4.16, and the viewer's content security policy
  no longer allows third-party hosts; `'unsafe-inline'` and `'unsafe-eval'` remain (7962a948).

### Search

- **Oldest sort returns the oldest matches.** The TUI asked for the newest 200 and reversed
  them; the backend has an oldest-first order that the web search uses too (b426006d,
  1afddeb0).
- **Filters and syntax.** A search with filters and no text lists the newest matches first in
  the web UI and the TUI. A numeric thread filter includes the thread's root message. Newest,
  Oldest and filtered searches honor `subject:`, `body:`, quoted phrases and `NOT x` / `-x`;
  `OR` is still dropped. The hints `from:`, `thread:`, `importance:`, `after:`, `before:` and
  `project:` now filter (c83a8cf7, f1cd9e24, a48854ad, 024a80e8).

### Web UI

- **The bearer token follows every link.** With `HTTP_BEARER_TOKEN` set, server-rendered
  links, GET forms and `fetch()` calls dropped `?token=` and got 401 (e2cc4f4a).
- **Third-party assets on `/mail` are pinned.** 33 assets carry SRI. Tailwind's play CDN and
  the mermaid ESM import are version-pinned without SRI; the Google Fonts stylesheet has
  neither a version nor SRI (236dea35).
- **Smaller fixes.** "Copy link", the `?` shortcuts panel and "Go to Projects" work. Search
  has Newest and Oldest orders, and a saved search opens in its own order and project. Inbox
  paging reaches messages older than the newest 10,000. Overseer recipients are active agents
  only (e2cc4f4a, 1afddeb0, 7f3438cb, 5acde5d7, 14f9381c).

### Terminal UI

- **Action-menu writes run their tools.** Renew, Release, Force-release, Approve, Deny,
  Block, Acknowledge and Mark read ended in "Action not supported on this screen".
  Force-release acts as `HumanOverseer`, so an active holder is still refused (a7968665).
- **Smaller fixes.** The Search Scope facet narrows message searches to a project or product.
  `.` on the Agents screen opens the agent's action menu. Threads `.` → Summarize shows key
  points and action items without an LLM call. The Reservations empty state says "Press n to
  reserve" (7b17927e, 8cb55d79, 2b318666, 4cbc1d11).

### Installer

- **Root installs no longer abort on archive ownership.** As root, GNU tar kept the build
  host's uid and gid on the extracted binaries, and the ownership check refused them with
  "Staged server source has unsafe ownership or link count". `install.sh` extracts with
  `--no-same-owner` (GH#339, a1e4a419).
- **`install.sh` no longer enables `lastpipe`.** With it, Bash 5.2 on Ubuntu 24.04 could
  crash inside the installer ("Installer failed (exit 139) at line 960") (GH#342, 607fce9f).
- **Old install-transaction history is pruned.** `install.sh` keeps the newest
  `AM_INSTALL_TRANSACTION_HISTORY_KEEP` entries (default 2, minimum 1) plus the one it just
  wrote, and never removes an entry that a live process is running a binary from (70501ca0).

### Dependencies

- **FastMCP 0.13.0 from crates.io.** The workspace no longer patches the eight FastMCP crates
  to a git revision of 0.10.0; it uses the published 0.13.0 crates, which contain the GH#321
  and GH#332 fixes the patch existed for. No source change was needed. `Cargo.lock` follows
  FastMCP's exact requirements: sha2 0.11.1, toml 1.1.8, syn 3.0.9 (78a16457).
- `fsqlite-vfs` 0.4.10 → 0.4.11, a lockfile-only patch update; the other FrankenSQLite 0.4
  crates stay at 0.4.10 (2eee4eec).
- Vendored web assets: DOMPurify 3.0.8 → 3.4.16 in the share viewer (7962a948).

### Known issues

- **Slow file reservations at swarm scale (GH#344, GH#345).** In the release smoke's 60-agent
  swarm phase, `file_reservation_paths` and `release_file_reservations` miss the 5 s p99
  budget, as they do on v0.3.38, and the `send_message` p99 and the archive-drain progress
  check miss theirs. f01409e4 moved the reservation median from about 13 s to about 4.7 s;
  the p99 is still about 15 s. No acknowledged message is lost across the mid-run kill and
  the integrity check passes. See the README's "Known limitations" and the receipts in
  `docs/evidence/release_smoke/`.
- **The cause of never-written orphan pages is not fixed (GH#291).** v0.3.39 stops treating a
  proven block of them as corruption; the database file is still extended by such pages.
- **A Linux lock-loss path during periodic sidecar inspection is still open (GH#343).** Its
  fix is held for qualification and is not in this release.

### Release verification

The release commit was gated on remote RCH workers with the pinned `nightly-2026-08-31`:
`cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings` and the test
suite, one package group at a time. Main was red on formatting and on eight test-target
Clippy lints when the release started; both gates were restored first (076c6bcb, 02c61ca6,
f751ff0b, 42ad0664). Every shipped target triple was checked before the tag.

The integrity-guard change was also run against a private copy of a real mailbox that
carries 425 never-written pages: v0.3.38 reports `integrity_check` red and writes no
backup; v0.3.39 passes the full check, names the pages, and records a verified snapshot
whose backup passes stock SQLite's `integrity_check`.

The bounded release smoke runs on the packaged Linux `am` with v0.3.38 as the
same-invocation control. Its swarm phase is red on both versions (see Known issues), so
the release rule for this version is no regression against the control: the candidate
must pass every phase v0.3.38 passes, lose no acknowledged message, pass the integrity
check after SIGKILL, and fail no soak or swarm check that the control passes. The tag is
published only under that rule. Per-package test counts, the smoke receipt and the
installer transcripts are in the
[v0.3.39 GitHub Release notes](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.39).

Archives are built with DSR native lanes, never GitHub Actions. Linux GNU targets need
glibc 2.28 or newer; the musl archive is static; macOS binaries need macOS 13 or newer.
`SHA256SUMS` is signed with minisign key
`RWTQGPeLsnm9G7VFdFWkkcRi3wJK/PqsYxWC+oLNN74W9IjBxRU1Xu70`.

## v0.3.38 — 2026-10-08 [Release]

Changes after the [v0.3.37 tag](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/tree/v0.3.37).

### Upgrade notes

- **No schema change.** v0.3.38 uses the v0.3.37 mailbox schema (v31) unchanged, so
  upgrading needs no migration. The usual rule still applies: stop every running `am`
  process (server, TUI, CLI) before you start the new binary on the same mailbox.
- **FrankenSQLite 0.4.10 is a data-integrity update.** The mailbox engine moves from
  0.4.9 to 0.4.10. That release fixes:
  - inserts inside a transaction that could silently corrupt a table b-tree;
  - a retried fsync after a failed WAL sync that could vouch for unwritten frames;
  - `UPDATE ... FROM` losing or repeating updates;
  - malformed index entries for non-integer rowid / `INTEGER PRIMARY KEY` values.

### Descriptor leak fix (GH #333, br-8r6dl)

**This is the release that carries the fix for the server descriptor leak.** On v0.3.36,
and on macOS also v0.3.37, a long-running server accumulated descriptors on
`storage.sqlite3` until it reached `RLIMIT_NOFILE`. Every tool call then failed with
`RESOURCE_BUSY ... unable to open database file`. Upgrade any server that has hit this.

- **Request-path reads share one live read pool** (1d994f1e).
  - Before: `fetch_inbox`, project resolution, the live read tools and MCP resource reads
    each built a fresh query-only pool, so every call opened one FrankenSQLite connection
    on `storage.sqlite3` and closed it again. On macOS and other non-Linux Unix, the engine
    cannot release that connection's descriptor while the pool holds read locks, so a
    busy server leaked descriptors on every read.
  - Measured on Linux with the engine's descriptor reuse disabled: 13 → 185 descriptors
    over 120 calls before the fix, 13 → 56 after.
  - Now one strict query-only pool per mailbox is shared, and recovery retires it.
- **The shared pool registry is bounded** (f523f04b).
  - It holds four entries. Eviction never closes a pool that a caller is still using.
  - An entry whose mailbox path now names a different file, or no file, is rebuilt.
    This covers a mailbox replaced by another process.
- **Live reads stay fresh.** Every caller of the shared lane gets its own read-cache
  generation, as the per-call pool did. Writes refresh cached agent rows only in the
  writing pool's scope. With one shared generation, `whois`, `fetch_inbox` sender
  resolution, `list_contacts` and agent resources would have kept serving an agent's old
  profile, contact policy or retirement after an update. Found in release review, fixed
  before release, and covered by a regression test (053335a0).
- **Search probes the database once per pool.** The lexical search health probe keys its
  memo by the shared engine pool, not by the per-call read scope. Searches therefore don't
  open a fresh connection on the live file each time, and the memo stays bounded
  (06b0a25c).
- **Residual on macOS: about 2 descriptors per write.** These come from the deliberate
  fresh-handle durability probe. Closing them needs the engine's descriptor reuse on
  Darwin, which is tracked in FrankenSQLite as bd-l0rbc and is not an Agent Mail change.
  Until then, the startup soft-limit raise from v0.3.37 (toward 65,536, or 10,240 on
  macOS) keeps a server far from the limit.

### Background recovery and maintenance

The server now finishes interrupted mailbox work by itself instead of waiting for the next
client call that touches it:

- **Closeout replay.** Durable acknowledgements and queued reservation releases are replayed
  by dedicated join-on-shutdown workers (br-bvq1x.8.3). The workers run in two independent
  lanes, so a stalled release archive cannot hold up acknowledgements. A supervisor
  restarts a failed lane with 1–60 s backoff (ae05cc37, c5594606). Bulk releases replay in
  resumable keyset pages.
  - A replayed release repair no longer panics the replay worker (97e5ae76).
  - A release batch writes its database closeouts and journal receipts before any archive
    follow-up, so blocked Git or filesystem work cannot strand them (1d1d0644).
  - Release replay defers, instead of blocking, while recovery promotion owns write
    admission (574c66d7).
- **Active lease artifacts** missing from the archive are rebuilt create-only from the
  database, without overwriting newer state (br-kp1in.19).
- **Accepted messages and attachments.**
  - Message bundles missing from the archive after an interrupted write are repaired by a
    cancellable path with bounded lock admission (dfaf839a, d331d749).
  - Staged-only attachments are recovered.
  - A missing committed attachment object is rebuilt only when the surviving bytes reproduce
    its exact Git object id (br-8j6cb).
- **Repair under contention.** Reservation, active-lease, message and agent-profile repair
  try database and archive admission without blocking. A contended project is deferred
  while other projects keep progressing, and recovery promotion takes priority over nested
  repair.
- **Unfinished lock waits are reported automatically.** The server reports their holder and
  waiter sites with bounded incident tracking, without waiting for an operator to ask for
  diagnostics (br-kp1in.29).
- **Archive index sync.** The shared archive `.git/index` is kept current off the commit
  path (br-0i0g4). This used to cost about 1 MB written per message on a 90k-file archive,
  and above 64 MB the index stayed permanently behind HEAD. The background sync never fails
  a read, never strands `index.lock`, and never overwrites staged changes.
- **First send after a start.** The message-id archive seed rescans after a concurrent
  append instead of failing that send (br-zh5wa).
- **Broken archive repositories.** An archive repo whose `.git` cannot be opened is
  refused, not treated as healthy, and failed archive writes are surfaced.

### CLI, doctor and guard

- **`am mail inbox` no longer marks messages read.** The server path now peeks, like
  `am inbox` and `check-inbox`.
- **`am macros start-session` / `prepare-thread` without `--agent-name`** let the server
  choose a name instead of inventing one client-side, which could collide with an existing
  agent.
- **`am mail summarize-thread`** prints the key points and action items, not just counts.
- **`am guard check`** honors `AGENT_MAIL_BYPASS=1`, `AGENT_MAIL_GUARD_MODE=warn` and
  `FILE_RESERVATIONS_ENFORCEMENT_ENABLED=false`, as the installed hook does.
- **Every command that doctor, hints, the README and the runbooks tell you to run now
  parses.** About 60 recipes used pre-verb `am doctor` flags that the CLI rejected.
- **Health reporting.** A release reconciliation that is converging is reported as
  reconciling, not as a stuck reconciler, and timestamps in the future are not counted as
  recent progress.
- **HTTP `--setup` timing.** HTTP startup preparation runs once, and `--setup` runs only
  after the listener is serving.

### Search

- **Subject Only / Body Only scope every term** on both the SQL and the lexical paths.
  A one-word Body Only search used to become an empty query that listed the project's
  oldest messages.
- **Per-tool engine settings are honored.** `AM_SEARCH_ENGINE_FOR_<TOOL>` overrides and
  `AM_SEARCH_SEMANTIC_ENABLED=false` are now consulted. The kill switch also keeps an
  explicit hybrid/auto request on the lexical tier.
- **No write lock for an empty prune.** A search-history prune with nothing to delete no
  longer opens a write transaction.

### Terminal UI

- **Controls do what their labels say.** Timeline filters and details, command-palette
  deep links, Messages presets (Urgent/High/Ack filter by importance and ack state), and
  "View reservations" for an agent.
- **Unreachable features are reachable.**
  - Keyboard move uses Ctrl+X / Ctrl+V, because Ctrl+M was indistinguishable from Enter.
  - Clear actions moved to `X`, off Ctrl+C.
  - Drill-down keys work.
  - Saved searches are shared.
  - Message toasts coalesce.
- **Key routing.** Every documented sub-pane key reaches its screen, and modal dialogs
  stop firing global shortcuts.
- **New:** a sender × recipient heatmap of recent message flow in Contacts (`n` cycles
  Table → Graph → Matrix).

### Dependencies

- FrankenSQLite 0.4.9 → 0.4.10 (mailbox engine; see the upgrade notes).
- franken-agent-detection 0.2.2 → 0.3.7. The detection API is unchanged, and the new
  optional session connectors are not enabled.
- comrak 0.55 → 0.56. Rendered Markdown still passes through Ammonia.
- A semver-compatible refresh of 83 registry packages.
  - The wasm-bindgen family is held at 0.2.127 / 0.4.77, because wasm-bindgen-futures
    0.4.79 would add tokio to `Cargo.lock`.
  - FrankenTUI stays at 0.7.0 and embedded Beads at 0.6.0.

### Release verification

The release commit was gated on remote RCH workers with the pinned `nightly-2026-08-31`. It
was checked against v0.3.37 in four ways:

- `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo check --workspace --lib --bins`, and portable-feature clippy for the two shipped
  packages.
- The full test suite, run one package at a time. Every failure was classified against
  v0.3.37.
- Two independent review rounds over `v0.3.37..v0.3.38`. They found the live-lane cache
  staleness and the per-search probe described above, and both were fixed before the tag.
- Real-service installer and upgrade checks against the published archives.

Per-package counts and the e2e transcripts are in the
[v0.3.38 GitHub Release notes](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.38).

Archives are built with DSR native lanes, never GitHub Actions. Linux GNU targets need
glibc 2.28 or newer; the musl archive is static; macOS binaries need macOS 13 or newer.
`SHA256SUMS` is signed with minisign key
`RWTQGPeLsnm9G7VFdFWkkcRi3wJK/PqsYxWC+oLNN74W9IjBxRU1Xu70`.

## v0.3.37 — 2026-10-05 [Release]

Changes after the [v0.3.36 tag](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/tree/v0.3.36).

### Upgrade notes (read first)

- **Stop every v0.3.36 `am` process that uses a mailbox (server, TUI and CLI)
  before starting v0.3.37 on it.** v0.3.36 embeds FrankenSQLite 0.3.18 and
  v0.3.37 embeds 0.4.9; the two engine lines must not share a live database.
  FrankenSQLite 0.4.9 refuses a read-write open while a 0.3.x engine holds the
  file, and v0.3.37 read-only commands never migrate a mailbox (below), but an
  old process joining a mailbox that a v0.3.37 server already has open is not
  detected.
- **The first v0.3.37 server start migrates the mailbox to schema v31.** v30
  adds `messages.archive_metadata_json`; v31 then rewrites every existing
  message row once through C SQLite (values unchanged) and checkpoints the
  WAL. On a large mailbox this takes a few seconds and temporarily needs free
  disk about the size of the `messages` table; the lexical search index is
  refreshed afterwards. Take a backup first (`sqlite3 storage.sqlite3
  ".backup storage.sqlite3.pre-v0.3.37"`) if you have no recent one.
- If an `am robot` or other read-only command reports that the mailbox schema
  is older than the binary, upgrade and restart the server that owns the
  mailbox (or run `am migrate` with no server running).

### Mailbox upgrade safety (br-2hpuk, P0)

- **Pre-v30 message rows read correctly after the v30 column is added.**
  v0.3.36 (FrankenSQLite 0.3.18) stored each row's rowid in the INTEGER
  PRIMARY KEY slot. After `ALTER TABLE messages ADD COLUMN
  archive_metadata_json` those records are one field short, and FrankenSQLite
  0.4.4 decoded them shifted by one column: inboxes looked empty and search
  found nothing, although C SQLite read the same bytes correctly and
  `integrity_check` passed. Two independent fixes: migration
  `v31_materialize_archive_metadata_json_on_messages` rewrites every legacy
  row as a full canonical record through C SQLite, and the mailbox engine moves
  to registry FrankenSQLite 0.4.9, which decodes such short records correctly
  (upstream a2398978a). A regression test writes the legacy rowid-in-slot
  layout and compares the runtime engine with C SQLite after v30 alone and
  after v31; on the previous engine pin it fails without v31 and passes with
  it.
- **Read-only commands never migrate or recover an existing mailbox.** A
  read-only `am robot` command used to fall back to the initializing open when
  its read-only admission refused, and so applied v30 to a live mailbox owned
  by a running v0.3.36 server. Robot reads now open an existing mailbox
  read-only or fail with an upgrade hint. The local fallbacks of `am agents
  list` and `am agents show`, `am agents resolve-pane`, and `am agents reap
  --dry-run` read a private snapshot of the mailbox, like `am mail inbox`,
  instead of a pool whose first use migrates the live file.
- **FrankenSQLite 0.4.9 replaces the patched 0.4.4 revision.** 0.4.9 contains
  the SQL compatibility, NOCASE, INSERT SELECT UPSERT and Linux descriptor
  repairs that the former pin backported, plus the short-record decoder fix
  and a guard against mixing engine lines on one database.

### Other changes since v0.3.36

- **Agent activity is recorded on use (GH #334).** `last_active_ts` used to
  move only at registration. Sending, replying, reading, acknowledging and the
  file-reservation tools now record the acting agent's activity (at most one
  write per agent per minute), so `list_agents` ordering, `active_within_days`
  and `am agents reap` see real activity.
- **Cross-project recipient names are refused instead of stranded (GH #335).**
  `send_message` auto-registration refuses (`CROSS_PROJECT_RECIPIENT`, nothing
  written) a recipient name registered in another project linked to the same
  product; project-qualified recipients are delivered over an approved contact
  link. Unknown names still auto-register.
- **Descriptor exhaustion is named and watched (GH #333, br-kp1in.17).**
  Failures at the descriptor ceiling report descriptor exhaustion; `health_check`,
  `am doctor` and `am robot health` show descriptor headroom and a rising
  descriptor floor; `am service install` renders `LimitNOFILE`.
- **A ref lock left by a killed writer no longer blocks every later archive
  commit (br-1l9mc).**
- **Search catch-up is shared and spurious full lexical rebuilds under concurrent
  sends are gone (br-ekdk1, br-th4ac).**
- **File reservations refuse orphaned-project placeholders.** `[unknown-project-N]`
  names data whose project row was deleted; it stays readable, and release still
  works, but it can no longer be granted new reservations.

- **Recover small archive deltas containing empty projects in place.** Missing
  project records no longer force a full mailbox reconstruction merely because
  they have no messages. Project and message limits apply independently;
  malformed metadata and conflicting message IDs roll back the transaction
  (`br-lwx55`, GH #284).
- **Restore valid backups when live health probing finds a truncated primary.**
  Proven header truncation now reaches recovery instead of aborting before
  backup selection. Other namespace and file-access refusals remain errors
  (`br-7o04e`).
- **Update WinSafe to 0.0.29.** Windows kernel API integration passes the
  native core suite: 1,873 tests, including no-clobber moves and setup
  replacement-race regressions.
- **Refuse mixed database generations during health probes.** Idle staging
  retains each database and recovery-sidecar identity, presence and content
  digest, then verifies the copied bytes and rechecks the source family.
  A concurrent replacement, rewrite, arrival or disappearance causes a retry
  instead of a verdict on mismatched files. Thirty-four focused staging,
  health and backup regressions pass (`br-zchj0`).
- **Update the terminal UI to FrankenTUI 0.7.0.** Console capability detection
  uses the new color-depth API and keeps monochrome, ANSI16 and ANSI256
  terminals from advertising true-color support. Platform backend selection
  remains explicit. All 3,392 selected console, TUI and golden tests pass
  without snapshot changes.
- **Keep Beads queries on the selected workspace and show current list results.**
  Commands clear the inherited `BEADS_DB` override, which could redirect a
  validated workspace query to another database. List decoding recognizes
  the current `issues` envelope instead of silently reporting no matches;
  ready-command arrays remain supported. Real Beads 0.6.0 integration tests
  cover both fixes.
  ([repair](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/dc856b33); `br-8nski`, `br-q0b1m`)
- **Update embedded Beads to 0.6.0.** Workspace discovery and real CLI
  integration pass 24 selected tests. Optional self-update features remain
  disabled, and the separate older SQLite engine keeps its existing patches.
- **Repair native Windows file and path handling.** Evidence-ledger writes
  no longer probe an incomplete drive prefix, file-lock contention uses the
  platform's actual error code, and setup status redacts native home paths.
  Free-space queries consistently reject missing paths on Windows and Unix.
  Native Windows core qualification passes 1,873 tests; Linux passes 1,960.
  ([repairs](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/4532724b))
- **Setup honors Claude Code's active configuration profile.**
  `CLAUDE_CONFIG_DIR` now selects the user and project-local MCP configuration
  authority, including relative overrides resolved from the launch directory.
  Invalid overrides fail before writes, and status checks inspect the exact
  project scope instead of allowing a healthy global entry to hide local drift.
  ([repair](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/360bf6f55aac553d6f5cc0e7dce8eb8f4cd685ac); `br-vcwkm`)
- **Antigravity setup writes a working HTTP transport configuration.**
  Generated entries use `serverUrl`, as required by the current `agy` CLI;
  the previous `httpUrl` field was interpreted as an incomplete stdio entry.
  Status checks recognize that mismatch and setup repairs existing entries.
  Gemini's separate `httpUrl` configuration remains supported.
  ([repair](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/038a7d18); `br-tip25`)
- **Mailbox dependencies move to FrankenSQLite 0.4.9.** SQLModel 0.5.0,
  Asupersync 0.5.0, FastMCP 0.10.0 and FrankenSearch 0.6.0 move together so
  database and reranker contexts remain compatible. FastMCP stays pinned to
  the upstream negotiation repair, preserving newer clients' initialization
  proposals. Embedded Beads retains its separate patched 0.3.18 engine.
  FrankenSQLite 0.4.9 includes the prepared-DML binding and stored
  CREATE-prefix fixes that a patched 0.4.4 revision carried during
  development (see "Mailbox upgrade safety" above). Migration tracking
  gains SQLModel's checksum column while preserving existing records.
  Upgrade qualification is tracked in `UPGRADE_LOG.md` and `br-5lgwn`.
- **Preserve parameters when replaying `INSERT ... SELECT` with UPSERT.**
  FrankenSQLite 0.4.9 resolves original UPSERT and RETURNING bindings before
  replaying materialized rows, including attached-database targets. This
  repairs the out-of-range binding error exposed by sibling-discovery
  persistence. Six SQLite differential tests and all twelve application
  sibling-discovery regressions pass.
  ([engine repair](https://github.com/Dicklesworthstone/frankensqlite/commit/746983217))
- **Bound retained database descriptors on Linux.** Repeated opens reuse an
  existing lock-domain descriptor after inode and access checks. Regression
  tests verify the descriptor bound, foreign-process lock exclusion, permission
  revocation, replacement paths and exclusive creation. Other operating
  systems retain their existing descriptor implementation.
  ([engine repair](https://github.com/Dicklesworthstone/frankensqlite/commit/e232519d3))
- **Update rustls to 0.23.45**, addressing `RUSTSEC-2026-0285` in the
  previous 0.23.43 dependency. Transport regression validation is tracked
  with the dependency upgrade above.
- **Update HTML sanitization to Ammonia 4.2.0**, including its HTML5ever
  0.40 and CSS parser 0.38 dependencies. Existing Markdown, XSS rejection,
  transport, and ACK-TTL regressions pass with the updated sanitizer.
- **Source builds pin FrankenSearch directly to an immutable git revision.**
  Cargo no longer reads a mutable sibling checkout, so updating that checkout
  cannot break this workspace. Package versions and features are unchanged;
  manual builds no longer require FrankenSearch or fast_cmaes siblings. (#325)
- **CLI commands discover a mailbox daemon's nondefault port.** Mail, inbox,
  registration and other proxy commands use verified listener hints for the
  mailbox's sole exclusive owner when no endpoint was explicitly configured.
  Explicit endpoints retain precedence; failed requests report the verified
  listener as a remediation hint. Dead or ambiguous listeners are ignored.
  (#323)
- **Browser health polling no longer runs slow snapshot work on HTTP workers.**
  `/mail/ws-state` now uses the existing bounded mail dispatch pool and request
  timeout. Saturated dispatch returns HTTP 503 while liveness remains available;
  snapshot payloads and method/WebSocket rejection behavior are unchanged.
  (`br-02zlk`)
- **Failed staged health probes retain a small private diagnostic report.**
  Doctor output includes the JSON report path after the temporary database
  copy is removed. Reports preserve the failure reason and its conclusive or
  inconclusive classification, cap text fields to keep each report below
  32 KiB, and contain no database copy. A report-write failure does not change
  the health verdict. The existing independent confirmation requirement before
  reconstruction remains in place. ([GH #300](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/300); `br-fw21x`)
- **The installers on `main` accept the release's documentation files.**
  Signed DSR archives include `README.md` and `LICENSE` alongside the two
  binaries. Bash and PowerShell now permit exactly those optional regular
  files, while rejecting unexpected paths, duplicate entries, missing binaries,
  and links. This correction follows the v0.3.36 tag: use the documented
  installer URL on `main`, not the installer script frozen at that tag.
- **Proactive exports use SQLite-compatible NOCASE ordering; automatic backup
  staging and retries are bounded.** With `INTEGRITY_CHECK_ON_STARTUP=true`, a live mailbox that
  passes canonical `integrity_check` could still fail `create_proactive_backup` every
  quick cycle, because the exported copy writes `COLLATE NOCASE` indexes in the primary
  engine's key order and canonical SQLite reads that ordering as corruption. Each failed
  cycle also preserved a ~24 MB staging directory with no sweeper. The
  [engine repair](https://github.com/Dicklesworthstone/frankensqlite/commit/ac4cbf1ad) (in FrankenSQLite 0.4.9)
  corrects ASCII case folding, punctuation ordering and embedded-NUL comparisons;
  canonical full-integrity validation remains strict. Four real export and
  public-backup regressions pass with this engine. Staging is now
  admission-controlled and descriptor-bound, retry admission persists across restarts,
  rotation can no longer overwrite quarantine evidence, and reclaim never touches a live
  database whose name carries a recovery marker.
  ([GH #326](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/326))
- **Installer cleanup preserves the original exit status.** The EXIT handler
  disables ERR-trap re-entry, avoiding a second generic error reported at line 1,
  and successful completion explicitly exits zero. An explicit completion marker
  prevents Bash 3.2 from masking fatal unset-variable errors. Expected GNU/BSD
  `stat` fallbacks and Git discovery probes no longer emit spurious ERR diagnostics
  on macOS. Full signed v0.3.36 installs pass through both file and stdin entry
  points on Linux and native macOS Bash 3.2; 22 exit controls preserve required
  client-setup failures. The reporter-specific environment in #327 remains under
  investigation.
  ([repair](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/9686e9b47c797d15c742585470f47e3bdb739488),
  [native-shell hardening](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/4d181f8a),
  [GH #327](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/327))
- **`am robot overview` is much cheaper at multi-project scale.** Per-project counting
  no longer issues a query loop: recipient counts come from one grouped query, a single
  reservation candidate scan supplies both counts and orphan-project visibility, and
  completed project history is skipped during inventory. The main enumeration work drops
  from `2 + 4 x project_count` statements to a small constant.
  ([GH #274](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/274))
- **ATC no longer stalls MCP under large agent populations.** Recency hydration runs in
  bounded slices before inference, notification admission is bounded before durable
  effects are written, and routine liveness sampling no longer appends ordinary messages
  to durable mail. Scheduling stays fair across deferred dispatch instead of reordering
  critical effects.
  ([GH #258](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/258),
  [GH #264](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/264); the first
  GH #258 hydration bound shipped in v0.3.31, so parts of this entry predate v0.3.36)
- **Integrity gating requires fresh, complete evidence before writes are released.**
  Corruption-recovery authorization is bound to a fresh observation epoch, the server
  refuses writes after a reconciled integrity failure, migrations are checksummed and
  drift is refused before pending work runs, and `am doctor` keeps complete hash-witnessed
  ref backups before any destructive recovery, failing closed on unowned or failed
  orphan-ref repair.
- **Message archives reconcile against verified Git objects, without clobbering.**
  Live mailbox rows reconcile with bounded catch-up and backfill against the configured
  live database rather than a snapshot, threaded archive bundles can be recovered from
  surviving inboxes, and the maintenance worker runs bounded archive healing. (`br-8j6cb`)
- **Search response caches preserve query identity and fail closed.** Cache generation
  changes are atomic with respect to reads and writes, query identity and grammar are part
  of the cache key so distinct queries cannot alias, and search fails closed when the
  sender visibility policy is unavailable rather than answering without it.
- **New: sibling-project suggestions.** The database can generate bounded sibling-project
  suggestions from live mailbox metadata, and the CLI exposes explicit task-informed
  sibling discovery with durable write reporting.
- **Further dependency updates.** Clap 4.6.7 (after parser and help regression tests),
  IndexMap 2.14.2, smallvec 1.16.1, and jsonwebtoken 11.1.0.
- **Lint gate repairs in `mcp-agent-mail-db`.** `SearchResponseCache::bump_epoch` no longer
  holds the entries write guard while acquiring the metrics lock — the epoch bump and the
  clear remain atomic with respect to `get`/`put`, which is what that function documents,
  but metrics bookkeeping now happens after the guard is released. A score blend uses
  `mul_add`, and two test assertions now report the offending value on failure. These were
  caught by `cargo clippy --all-targets -- -D warnings`; `cargo check` and a plain
  `cargo test` both passed with them present.
- **The test suite builds again.** Two separate refactors in this window left test-only code
  that no longer compiled, which `cargo check` and a plain `cargo test` could not surface:
  fixtures in `cleanup.rs` debug-formatted an `Outcome` whose success type is a pooled
  connection (Asupersync's `Outcome<T, E>` derives `Debug`, so it only *has* `Debug` when
  `T: Debug`), and `tests/atc_notification_admission.rs` still constructed `Config` with an
  `atc_executor_mode` field that had moved to the `AM_ATC_EXECUTOR_MODE` environment variable
  and the server layer. Both are fixed, and the failing fixtures now report which outcome
  variant they actually got instead of printing the whole value.
- **ATC fails closed after a population refresh failure**, keeping the last good roster
  snapshot for retries rather than proceeding against a partially-loaded population, and the
  wider ATC reliability series is folded in.
- **`am robot overview --counts` skips more history.** Recipient counting no longer walks read
  non-acknowledged history, and counts-only mode skips known-project reservation history
  entirely, on top of the earlier per-project query-loop removal.
  ([GH #274](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/274))
- **Lint gate repairs in `mcp-agent-mail-server`.** Assertions that checked emptiness now print
  the offending value, a constant-size chunk walk uses `as_chunks`, a retry-window computation
  uses `Duration::saturating_sub` instead of an unchecked `Instant - Duration`, and two
  `#[allow]`s are recorded deliberately: `redundant_pub_crate` on items that `atc.rs` re-exports
  through `pub use engine::*` from a `pub mod atc` — widening them to `pub` would enlarge the
  crate's public API — and `dead_code` on two engine-local duplicates of
  `atc_sync_population_from_db`/`atc_tick` that the canonical re-exports shadow, kept rather
  than deleted while the ATC work tracked in GH #264 is still in flight.

### Release verification

Run through the RCH worker fleet on the pinned `nightly-2026-08-31`, split into
crate groups because the fleet was saturated:

- `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo check --workspace --lib --bins`, and portable-feature clippy for the
  shipped packages: pass.
- Tests: server 5,378 passed; tools 1,149; core 2,074; db library 3,420 and
  integration 765; CLI library 2,917; `mcp-agent-mail` 52. Known failures, all
  classified against the previous HEAD (`21a25c2b`, FrankenSQLite 0.4.4) on the
  same workers:
  - two `robot overview` tests that insert rowid `i64::MAX` hit a FrankenSQLite
    0.4.9 bug (fixed upstream, unreleased; `br-9pnpe`). Mailbox ids never
    approach that value.
  - three conformance tests fail identically at `21a25c2b` (test isolation:
    a sticky write-back durability flag; `br-odkc4`).
  - load-only timeouts (autocommit storm init-gate wait, index freshness lag,
    e2e-runner child timeout) pass when rerun alone; CLI integration tests that
    spawn the `am` binary were lost to worker-side artifact cleanup and are
    covered by the black-box release smoke and installer e2e on the published
    binaries.
- Regression matrix for br-2hpuk (runtime engine vs C SQLite on the legacy
  rowid-in-slot layout): FrankenSQLite 0.4.4 without v31 misreads every row;
  0.4.4 with v31, and 0.4.9 with or without v31, read every row correctly.

### Build and compatibility notes
- **Toolchain unchanged and load-bearing:** the pinned `nightly-2026-08-31` in
  `rust-toolchain.toml` and the declared `rust-version = "1.100"` are what the lint gate is
  calibrated against. Building with a different nightly can change which lints fire.
- **crates.io is not a distribution channel for this project.** Every workspace member sets
  `publish = false` ("Workspace depends on unpublished sibling path crates, so cargo publish is
  not viable"), so the Asupersync `Outcome<T, E>` change described above cannot affect
  downstream crate consumers of this repo — there are none. It matters only when building this
  workspace from source, and to other projects that depend on Asupersync directly. Anyone
  moving to Asupersync 0.5 should expect `{value:?}` on an `Outcome` to stop compiling wherever
  the success type is not itself `Debug`, and it will surface only under `--all-targets`.

## v0.3.36 — 2026-09-16 [Release]

Changes after the [v0.3.35 tag](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/tree/v0.3.35),
reviewed through 2026-09-16 and published as six platform archives.

### Fixed

- **Filesystem and TUI regression tests use private, real fixtures.** Missing
  paths no longer depend on host-global directories, permission-denial tests
  drop root privileges before attempting writes, and healthy TUI snapshots
  initialize a real database. Existing golden output remains unchanged.
  ([tests](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/eeff5d0f))
- **Explicit sender credentials accept leading hyphens.** Generated tokens
  beginning with `-` are now accepted as `--sender-token` values instead of
  being parsed as command-line options. Following options still parse normally;
  token validation and explicit-identity requirements are unchanged.
  ([implementation](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/2a00d06b))
- **Windows recovery can flush and reopen promoted databases.** Recovery now
  opens directory and database flush handles with the write access Windows
  requires, without truncating their contents. SQLite path validation waits
  for a complete drive or UNC root before inspecting canonical verbatim
  paths. Native Windows regressions cover repeated promotion, receipt failure
  rollback, and preservation of a committed recovery generation.
- **Backup retention follows the configured database.** Custom database
  names and locations now receive the same inventory, verified-snapshot
  pinning, and rotation as the default mailbox. Timestamped backups use their
  recorded generation instead of copied filesystem modification times;
  quarantine remains under the archive root and failed cross-device moves
  leave the source backup intact.
  ([implementation](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/05682121))
- **Recovery rollback preserves collisions and flushes every restored parent.**
  A newly occupied original path is left untouched while independent files
  are restored. A failed directory flush no longer prevents the remaining
  restored parents from being flushed; failures are reported together.
  ([implementation](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/9d46c65421e8ac5f8a04631d4e3a0d1a5e65effb))
- **The pinned FrankenSQLite engine compiles on Windows.** Its namespace
  generation probe now reads the synchronized file identity instead of comparing
  the identity with its mutex. Native Windows namespace tests cover the fix;
  the existing SQL and WAL compatibility changes remain in the dependency pin.
  ([engine fix](https://github.com/Dicklesworthstone/frankensqlite/commit/2633b38a26bde68db23172b12aa402ed698cc309))
- **Share snapshots preserve an occupied destination.** Publication now uses
  an atomic no-clobber operation, retains the private completed image when
  publication fails, and flushes the parent directory on Unix before reporting
  success. Collision and durability failures remain explicit.
  ([implementation](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/f0970cf0))
- **End-to-end checks isolate their artifacts and mailbox state.** HTTP
  subsuites write separate traces; guard fixtures respect active reservations;
  macro sessions complete the MCP handshake and wait for actual responses.
  Missing responses no longer count as successful macro calls.
  ([HTTP](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/c7a530a9),
  [guard and macros](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/db4cade2))
- **Stdio clients can propose newer MCP protocol versions.** Initialization
  negotiates the supported version and leaves a usable session instead of
  rejecting a valid proposal before negotiation. Malformed proposals and
  messages mixing incompatible protocol eras still fail explicitly.
  ([#321](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/321),
  [implementation](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/eb90c26c))
- **Setup refuses to overwrite a token file changed during configuration.**
  Token resolution retains the original file contents, identity, and parent
  directory authority through the save. Concurrent edits, replacements, and
  newly created files require a fresh setup attempt, including when the token
  was supplied explicitly. Existing permission and Git-secret protections
  remain enforced.
  ([implementation](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/feefb9bbd30c4b1782ac6b52c092d41a8b9ddc6b))
- **Contended writes release their pool connection before retry backoff.**
  Each retry acquires its own connection, allowing unrelated reads and writes
  to use a small pool while the failed operation waits. Successful message
  writes retain their connection for the post-commit consistency sample.
  ([implementation](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/69fe649a8704a40f11031d93e2b93a79f5cad9a0))
- **Engine cursor-state errors no longer falsely block all writes.** Complete
  recognized cursor-type diagnostics are engine limitations; explicit or mixed
  corruption evidence still trips the breaker. WAL/SHM classification matches
  complete tokens so a freelist "walk" is not mistaken for WAL damage.
  ([#320](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/320))
- **Prepared UPDATE and DELETE bind indexed predicates correctly.** The engine
  numbers parameters before compiling reordered index probes, preventing a later
  WHERE condition from using an earlier parameter's value. CREATE TABLE storage
  also normalizes the prefix that canonical SQLite requires for ADD COLUMN,
  preserving the original table body and expression parentheses.
  ([engine fix](https://github.com/Dicklesworthstone/frankensqlite/commit/c76b22ec557344bf173f61e8f63580670d99ee62))
- **Reservation reads remain available when corruption blocks writes.** The
  six reservation lookup/list paths no longer apply the write breaker's
  refusal. Reads still report errors and trip the breaker when they discover
  corruption; reservation mutations remain blocked.
  ([#319](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/319))
- **Committed message retries do not depend on scanning the archive.** Matching
  idempotency keys replay the original result even when IDs are exhausted or
  a cold archive scan would fail. Fresh messages still validate the archive
  and elect their ID transactionally, with the scan outside the transaction.
- **Readiness responses do not wait for optional diagnostic refreshes.** Project
  and message counts plus ATC sidecar checks refresh on the existing HTTP
  runtime, with only one refresh in flight. Responses expose cached or unknown
  values and sample age; failed refreshes do not make old counts appear fresh.
  The database readiness checks remain required.
- **Doctor reads committed WAL state without rebuilding away corruption.**
  Unix probes can stage a live FrankenSQLite family through the engine's
  shared file descriptors, retaining namespace and checkpoint locks while
  checking source bytes and identity. Private canonical checks now see
  WAL-only schema versions and damaged physical pages without releasing a
  live writer's locks. Logical VACUUM exports remain separate and cannot
  establish physical integrity.
- **Deferred WAL commits remain visible after an external reader releases.**
  The complete FrankenSQLite dependency family is pinned to immutable
  revision `c76b22ec557344bf173f61e8f63580670d99ee62`, carrying the upstream WAL
  lifetime repair while retaining Asupersync 0.4.9. Commits remain independent
  of reader-blocked checkpoint completion; subsequent maintenance makes the
  committed row visible to a fresh canonical reader.
  ([upstream repair](https://github.com/Dicklesworthstone/frankensqlite/commit/fa6eebc318ee41230ecd7f85febce7a6f0f2326c))
- **Read-only mailbox probes work alongside live writers and empty WALs.**
  The engine binds an existing WAL under shared locks, admits protected empty
  snapshots without writing reader marks, and distinguishes an active rollback
  journal owner from an abandoned journal requiring recovery. Cold checkpoints
  initialize through the normal recovery protocol. Migration completion also
  initializes the WAL index before reporting success.
- **VACUUM exports reopen as standalone read-only databases.** Exported images
  carry the standalone journal header while preserving application and schema
  metadata. Canonical import verification uses a private physical copy so it
  cannot disturb the migrated database's native locks.
- **Robot search refreshes a reconstructed mailbox's live lexical index.**
  Native live mailboxes use guarded read-only database connections for the
  refresh, while query results remain based on a private snapshot. If the
  index writer is busy, search still returns those results with a refresh
  warning and unavailable index health. A later successful refresh restores
  health. Canonical and archive fallback snapshots cannot publish into the
  live index.
- **Search retries a rebuild interrupted by mailbox writes.** Interactive
  lexical search retries when a source change invalidates an unpublished
  backfill, with a bounded retry budget. The rejected writer is rolled back;
  unrelated errors still fail immediately.
  ([implementation](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/30755f68db1ee7f674c239f46d791ef5d1e8c3a9))
- **Relevance pagination recognizes its boundary after corpus growth.**
  When the boundary message is still present, its ID anchors the next page
  even if newly indexed messages changed its BM25 score. This prevents the
  preceding page from replaying solely because those scores shifted.
- **Explicit legacy paths cannot silently select a UTF-8 alias.** Import and
  status commands reject non-UTF-8 source, destination, and resolved path
  authorities before converting them to database or receipt strings.
  ([implementation](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/acdac5aa389be45d99603189214af67ed5b0830b))
- **Failed imports retain the held mailbox lock while staging partial output.**
  Retry readiness checks include leftover WAL/SHM files and validate retained
  receipt directories. Partial archive contents are staged without moving the
  activity lock; a retry is reported ready only when its target is usable.
  ([retry checks](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/d4ee8de9383192eb750f201269ac05f4d6a06f54),
  [lock preservation](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/5766634ae01f0b71cb25077f91e551615d1b536c))
- **Contact-response errors explain the request direction.** A missing directed
  request now identifies the two agents and projects and explains which agent
  belongs in `from_agent`. The tool does not retry the reverse direction or
  approve a different request.
  ([implementation](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/58979629fe0b94b4d84a4fb6aeb25c1086fe4b18))
- **Overview batches counts across projects.** `am robot overview`
  replaces per-project message-count queries with one grouped query and counts
  active reservations from one fleet-wide candidate scan. Release-ledger
  filtering and orphan-project visibility are preserved. `--counts` uses the
  same aggregation; separate CLI processes do not share the snapshot cache.
  ([#274](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/274))
- **Reconstruction dry-run validates a real candidate.** The doctor now
  builds the same archive-and-salvage candidate as reconstruction in private
  scratch space, checks full integrity and the promotion receipt's stable-key
  continuity rules, and reports accepted candidate counts or an actionable
  refusal. JSON output is a single document and refused previews exit nonzero.
  The live database and archive remain untouched; promotion still revalidates
  under its own locks.
  ([#271](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/271))
- **Starting a server preserves MCP client configuration.** Bare interactive
  `am` and `am serve-http` no longer repoint existing project/user clients to a
  temporary server. Use `am setup run` or the new `am serve-http --setup` flag
  when client configuration should change.
  ([#318](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/318))
- **Verified CLI sends accept redacted delivery receipts.** The fail-closed
  send profile could deliver a message and then report an unexpected response
  shape. The CLI now recognizes native redacted receipts, keeps the message ID
  and verification result, and omits message contents from its output.
- **Offline agent registration uses the native identity workflow.**
  `am agents register` now issues and persists a sender credential and archives
  the agent profile, matching the server-backed path. Registration-proof and
  mailbox-owner refusals remain enforced before local mutation.
- **Reservation normalization recognizes authoritative project human keys.**
  The doctor accepts an artifact's project slug or its matching database human
  key, allowing proven legacy migration and stale-generation quarantine while
  leaving unrelated project payloads untouched.
  ([#271](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/271))
- **Lexical search notices edits and deletions below the highest message ID.**
  Transactional change counters invalidate stale hits and cached misses without
  rescanning an unchanged mailbox. Append-only changes retain incremental
  backfill; edits, deletions, and replaced source files rebuild the index.
  A source changed during rebuilding cannot publish partial results or a fresh
  completion marker. Older databases without counters use a pinned read and
  content verification. This is the independent br-2xdhw implementation of the
  problem discussed in [PR #316](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/pull/316).
  ([freshness implementation](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/8a0675864ea4c81ad25a41937c392e265ba95462))
- **Private snapshots and concurrent mailboxes keep separate search contents.**
  Snapshot searches use a private disk-backed Tantivy index, preserving lexical
  syntax without rewriting the live index or its completion marker. Message
  indexing now takes an explicit mailbox and committed message ID, rereads the
  current row, and rejects updates for another source; delayed notifications
  cannot overwrite newer text with a caller's stale copy.
  ([source binding](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/f2da49585d77bd98dadf1ba31f5050c9c2013c2a))
- **Committed delivery does not wait behind a lexical rebuild.** Best-effort
  indexing skips a busy index and invalidates cached search results. The durable
  change counter lets the next search catch up from the committed mailbox.
  Each backfill pass stops at its initial maximum message ID, so continuing
  deliveries cannot make the scan follow an ever-growing tail.
  ([implementation](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/1d87eacc512fcb6447986f624bd18787696d393b))
- **`am doctor health` no longer fails on unusable diagnostic history.** A
  stale `.doctor/latest` report that is zero-byte, truncated, or not a doctor
  report at all used to abort the command with a bare
  `parsing report.json: EOF while parsing a value at line 1 column 0` *after*
  every live check had already passed, so a healthy mailbox reported a hard
  failure with no path and no remedy. Unreadable history is now reported as
  unknown rather than unhealthy: health names the offending report and how it
  is damaged, falls back to the newest report that does parse, and lets only a
  report it could actually read set the exit code. Recorded `actions.jsonl`
  bytes are surfaced as crash evidence with an `am doctor undo <run> --dry-run`
  inspection path, and nothing on disk is moved or removed — health stays a
  read-only probe. A readable report carrying findings still exits 1, and a
  `latest` run with no `report.json` at all keeps its existing exit 1 under
  `fm-doctor-state-files-orphan-run-dirs`. `am doctor triage --json` gained
  `report_usable` and now reports `total_findings: null` for a present but
  unreadable report, instead of a `0` indistinguishable from a clean scan.
  (GH#315)
- **Setup detects OMP installations selected by runtime overrides.** Automatic
  `am setup run` and `am setup status` now use the existing OMP configuration
  resolver alongside the upstream filesystem detector. Installations selected
  through `PI_CODING_AGENT_DIR`, `PI_CONFIG_DIR`, `OMP_PROFILE`, or `PI_PROFILE`
  no longer need explicit `--agent omp` selection. Invalid active profiles are
  reported as undetected without hiding other agents; explicit detector roots
  and connector filters retain their behavior. The real-process regression
  matrix runs on Unix; native Windows profile isolation remains unverified.
  ([implementation](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/6b9e84541ac98dc391453f74ba3957e02f4eba9f),
  [br-86hk0](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/blob/ce66a70cadc20de9baab37b1c348daeaa02934f5/.beads/issues.jsonl#L1654))
- **Configuration reset reloads user-file values and rejection state together.**
  After replacing or repairing `config.env`, `Config::reset_cached()` starts a
  new generation for both parsed settings and the file authority. In-flight
  readers may finish with their old snapshot but cannot populate the new cache
  with stale credentials. Existing `Config` clones retain their snapshots.
  ([implementation](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/ce66a70cadc20de9baab37b1c348daeaa02934f5),
  [br-e6oxx](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/blob/ce66a70cadc20de9baab37b1c348daeaa02934f5/.beads/issues.jsonl#L2151))
- **Observed in-place configuration rewrites are rejected.** User env-file
  reads require repeated bounded byte reads and stable metadata, so retaining
  the inode and restoring mtime no longer bypasses the generation check.
  Rejection still suppresses stale legacy-file fallback. This detects observed
  races; it does not lock out a writer that changes and restores bytes between
  observations.
  ([implementation](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/3e034b965c81e5e33152e8a6795af74f4ac1a905),
  [br-sh712](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/blob/ce66a70cadc20de9baab37b1c348daeaa02934f5/.beads/issues.jsonl#L2546))
- **Secret-bearing setup files keep owner read/write access.** Native setup and
  installer writers publish private `0600` files and backups, including when the
  old file is read-only or group-readable. Permission repair also runs when
  configuration content is unchanged. TOML installation uses the private
  backup/replace helpers and checks source identity around the backup.
  ([implementation](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/f9e4ee92a78f0c212b81c611b94019f41ac1a063),
  [br-atwzh](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/blob/ce66a70cadc20de9baab37b1c348daeaa02934f5/.beads/issues.jsonl#L1965))

### Added

- **Explicit sender-token selection for CLI deployments.** Set
  `AGENT_MAIL_REQUIRE_EXPLICIT_SENDER_TOKEN=1` to require a token supplied by
  flag, file or environment and refuse persisted-identity token reuse. The
  shared policy covers send, queued-send replay and contact handshakes;
  automatic reuse remains the default. This is a CLI credential-selection
  policy, not MCP session identity or isolation between processes sharing an
  OS account.
  ([#280](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/280))

### Release verification

- The final pre-version-bump workspace run passed **17,547 tests**, with
  **36 existing skips** and no failures. The recorded source remained unchanged
  throughout the run. Workspace/all-target check, strict Clippy, and formatting
  checks passed. All six released targets passed runtime checks: native Linux
  x86_64 GNU/musl, GNU ARM64 under QEMU, native Windows, native Apple Silicon,
  and Intel Mac under Rosetta. Both container architectures passed 22 real
  HTTP/persistence checks. Signed v0.3.35-to-v0.3.36 upgrade and forced reinstall
  preserved the existing mailbox and archive. GitHub assets were downloaded
  anonymously and verified against the established minisign key.
- **Mac builds require macOS 13 or newer.** Zig crashed during final linking;
  LLVM 22 successfully linked the preserved optimized objects through RCH.
  The minimum matches the native dependencies' deployment target. Linux GNU
  builds require glibc 2.28; the musl build is static. No GitHub Actions ran.
- **Fresh-install tests preserve the doctor's actual exit status.** Healthy
  output and reported findings are checked separately, and panic output cannot
  pass as an expected findings exit. Structured traces retain both the actual
  status and allowed status set.
  ([exit assertions](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/d2e6ae20a4a70f9199533442c6d818b32720491b),
  [crash classification](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/2a73f0f745803173ba82a3a36c6e412ade3c5598))
- **Robot metrics have a live-server regression.** The integration test starts
  a real HTTP server, sends MCP health calls, and checks that the metrics report
  the live server as their source and include those calls. Offline fallback has
  separate assertions.
  ([regression](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/a89eba7300b0d5d7113530c6245cd7bb34038dfb))

## [v0.3.35](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.35) — 2026-09-09 [Release]

The tag was created at 04:12:42 UTC from
[this source commit](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/56bb26d747ebd87bbb233d5a19cf268ade522d82).
The GitHub Release was published at 05:54:10 UTC with six platform archives,
checksums, a checksum signature, and the update manifest. Publication metadata
was verified again on 2026-09-11; asset listing alone is not a new installation
or platform-validation receipt.

This patch closes the authorization gap left after PR #310: the agent
lifecycle tools require the registration token when called over HTTP. It also
carries the bounded tmux probe reader work that landed on `main` after
v0.3.34 (8f1fec3f: stdout is drained within the child deadline without
detached reader threads, and incomplete facts are discarded on timeout, I/O
failure, or output over 1 MiB). FrankenSQLite remains pinned to 0.3.18 with
SQLModel 0.4.0, Asupersync 0.4.9, and FastMCP 0.7.1. The release configuration
enables lexical search in portable binaries.

### Security

- **Lifecycle tools require the registration token over HTTP** (follow-up to
  [PR #310](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/pull/310),
  option (c) of its review). `retire_agent`, `unretire_agent` and
  `deregister_agent` accepted a tmux pane bound to the agent in place of the
  `registration_token` on every transport. Over stdio that pane is the
  caller's own; over `am serve-http` the pane id and — since GH#310 — the
  tmux socket to look it up on arrive from the client (`X-Tmux-Pane` /
  `X-Tmux-Socket` headers, or a body `pane_id`), so a remote caller that
  named another agent's pane could retire or deregister that agent without
  ever holding its token. Authorization is now decided by a per-transport
  policy (`LifecycleAuthPolicy`): `TokenOrBoundPane` over stdio (unchanged),
  `TokenRequired` over HTTP. The daemon stamps a transport-owned
  `call_transport = "http"` argument on every lifecycle call it forwards,
  overwriting any body value, and the tools treat an absent value as stdio;
  a present-but-unknown value is an `INVALID_ARGUMENT` refusal, never a
  downgrade. An HTTP call without a token is refused before any tmux probe
  runs. The `AUTHENTICATION_REQUIRED` refusal now says which transport and
  policy applied (`transport`, `policy`, `reason` = `token_required` /
  `token_mismatch` / `no_bound_pane`) and where the token comes from (the
  `registration_token` field of the register_agent / create_agent_identity /
  macro_start_session response). A supplied-but-wrong token stays loud on
  both transports; registration, `macro_start_session` reuse and
  `resolve_pane_identity` keep using the caller's pane and socket exactly as
  in v0.3.34. Tests: HTTP + bound pane without token is refused (and does not
  probe), HTTP + valid token is allowed, stdio + bound pane is allowed, a
  body-forged `stdio` transport is overwritten by the daemon, malformed
  socket headers behave as before.

### Also in this tag (landed on `main` after v0.3.34)

- **Tmux probe readers are bounded** (8f1fec3f, closes the v0.3.34 known
  issue): stdout is drained within the child deadline without detached reader
  threads; on timeout, I/O failure, or output over 1 MiB the child is reaped
  and the facts are discarded as unverifiable.
- **Reservations fail closed on every unverifiable acquire** (404caf6d).
- **Doctor/database recovery hardening** (br-l1q6z series): archive rebuilds
  are promoted over a source whose `integrity_check` raises (GH#312), a
  corrupt primary is recovered from the Git archive with the bytes
  quarantined, doctor integrity stages a physical family copy under exclusive
  FrankenSQLite namespace flocks so `VACUUM` cannot hide damage, index
  key-order complaints are classified as index-only damage, crashed recovery
  mutations stay on one breaker lineage, and proactive backups are reused
  only when the verified generation is unchanged.
- **No stale contact intro after auto-accept; `NOT_FOUND` is not a storage
  failure** (GH#313, 708ae6ba). **Pre-push guard scan is bounded and batches
  its git work** (PR #314, 4717f869). Archive mail UI is served without
  SQLite and cancelled DB polls are refused (07c94443). Test fixtures are
  isolated from process env and operator databases.

## [v0.3.34](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.34) — 2026-09-08 [Release]

Published at 02:58:05 UTC from
[the frozen release source](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/0125f0505fa0ba604dbbbb580fad56d283e46488).
This patch makes identity lookups return when tmux stalls and preserves network
roots in Windows inbox snapshots. FrankenSQLite remains pinned to 0.3.18 with
SQLModel 0.4.0, Asupersync 0.4.9, and FastMCP 0.7.1; those dependency versions
already shipped in v0.3.33. Portable binaries include lexical search.

### Security

- **Tmux identity probes have a deadline** (follow-up to
  [PR #310](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/pull/310)).
  `X-Tmux-Socket` lets a caller steer the pane-facts queries at a socket of
  its choosing, and those queries ran `tmux` through an unbounded
  `Command::output()`. A socket held by a listener that accepts the
  connection and never answers (`nc -lU /tmp/x`) therefore blocked the
  identity tool call — and its dispatch slot — for as long as the listener
  lived. Registration, `macro_start_session` reuse, lifecycle
  authentication, `resolve_pane_identity`, bare/composite key normalization,
  the GH#252 live-holder check and the record liveness probe now spawn
  `tmux` with a 2 s deadline (`AM_TMUX_PROBE_TIMEOUT_MS`, clamped
  50–60000): at the deadline the child is killed and reaped, a
  `TMUX_PROBE_TIMEOUT` warning is logged, and the query reports pane facts
  unavailable — the same degraded outcome as a missing `tmux` binary. A
  liveness probe that times out is *unverifiable*, never *dead*, so a stalled
  server can neither enable adoption nor a cleanup purge. The ambient probes
  (the caller's own `$TMUX_PANE` composite lookup, stale-identity cleanup)
  get the same bound. This bounds the caller's wait; the descendant-held stdout
  reader limitation is recorded under known issues below.

### Fixed

- **Windows UNC roots survive SQLite URL round trips.** Ordinary and extended
  network roots retain their leading separators, allowing read-only inbox
  snapshots when temporary storage is on a UNC path. The regression covers
  local SMB shares; it does not certify every network server or long-path
  variant.

- **`resolve_pane_identity` without a `pane_id` ignores the caller's tmux
  socket.** The `$TMUX_PANE` fallback names this
  process's own pane, on its own server; a caller-supplied
  `tmux_socket_path` (or the daemon-injected `X-Tmux-Socket`) was
  nevertheless used to resolve it, so the caller's server was asked about the
  daemon's pane id and a colliding `%N` there could verify the wrong pane.
  The socket now applies only to an explicit `pane_id`.

### Distribution and upgrades

- **Both binaries ship for six targets:** GNU Linux x86_64 and ARM64, static
  musl x86_64, macOS ARM64 and Intel, and Windows x86_64 MSVC. GNU binaries
  require glibc 2.28 or newer; Windows uses static CRT and system DLLs only.
  Eleven flat archives, eleven checksum sidecars, a release manifest,
  `SHA256SUMS`, and its minisign signature make 25 uploaded assets. Every draft
  and public asset was independently downloaded and verified against the executed binary
  hashes. GitHub's two automatic source archives are separate from that count.
- **GHCR now publishes the same release binaries for amd64 and arm64** under
  `v0.3.34`, `0.3.34`, `0.3`, and `latest`. Both images pass non-root HTTP
  messaging and restart/archive checks; anonymous registry reads match the
  tested image digests. The container recipe uses architecture-specific
  BuildKit package-list caches outside the image layers. All builds and
  publication used DSR/fleet tooling; GitHub Actions remained disabled.
- **Homebrew and ACFS agree with the release.** The
  [Homebrew update](https://github.com/Dicklesworthstone/homebrew-tap/commit/70888dea15d78e824814d5ada9f44e29c6f4dca1)
  pins v0.3.34 and all four archive hashes. The required ACFS checksum refresh
  passed; Agent Mail's unchanged public installer matches its existing pin.
- **Signed upgrades preserve mailbox state.** The actual v0.3.33-to-v0.3.34
  update and forced signed reinstall preserve existing messages, identities,
  receipt rows, and archive bytes. A new message survives process exit and
  reaches the archive. Fresh public Bash installs also pass on the build host
  and a separate host. These are validation results for the existing signed
  updater, which first shipped in v0.3.33.

### Validation and known issues

- Workspace/all-target `cargo check`, Clippy with warnings denied, and
  `cargo fmt --check` pass. The focused identity/path selection passes 123
  tests; doctests pass 4 with 21 ignored. The GNU binaries pass the canonical
  nine-phase mail workflow with 42 assertions. Native Windows and macOS ARM64
  checks pass; Intel macOS runs under Rosetta and Linux ARM64 under QEMU.
- The pre-version-bump workspace gate ran 17,384 tests: 17,372 passed,
  12 failed, and 37 were skipped. Two passing fixtures were reported as leaky.
  All 12 failures also appear in v0.3.33's recorded gate; this is not an
  all-green workspace claim. Failures cover integrity/lock handling, legacy
  configuration, an external SQLite reader, archive HTTP error responses,
  static export, and ATC learning. Final compiler, executable, and publication
  evidence is summarized in the
  [release record](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/blob/0ca77962e81d52e2f51355dd496709d1a32efa7a/.beads/issues.jsonl#L2266).
- The previously tracked FrankenSQLite bound-UPDATE persistence,
  ADD COLUMN catalog-normalization, and foreign SQLite WAL-reader boundary
  defects remain open. This release does not change the engine version.
- Post-release source review found that a descendant retaining tmux's stdout
  pipe can leave the detached reader alive after the caller times out.
  [br-tl2sg](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/blob/0ca77962e81d52e2f51355dd496709d1a32efa7a/.beads/issues.jsonl#L2564)
  remains open; the release tests do not prove reader cleanup in that case.
- Native UNC checks exercise localhost SMB, not every network server or
  long-path variant. The v0.3.33 comparison executable timed out on ordinary
  UNC after local setup/readback succeeded; its extended-UNC case was not
  reached. Homebrew syntax/formula validation passed; a fresh `brew install`
  and the full PowerShell installer flow were not rerun.

### Completed workstreams and representative commits

The Windows path workstream
[br-bzh9p](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/blob/0ca77962e81d52e2f51355dd496709d1a32efa7a/.beads/issues.jsonl#L2117)
and distribution workstream
[br-itacp](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/blob/0ca77962e81d52e2f51355dd496709d1a32efa7a/.beads/issues.jsonl#L2266)
are closed. The tmux changes are follow-ups to PR #310, which closed before
this release; the new reader-lifetime issue remains separate.

**Representative commits:**
[tmux deadlines and ambient socket routing](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/57bb812077082681a3b4764233ec37102bfacd6e),
[Windows UNC round trips](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/b8e6076d21fa7753af23df360bd9d7764324b3b8),
and [container package-cache handling](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/9a8c69b8de5feb85f5cea60a698f8bb1c6553db7).

## [v0.3.33](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.33) — 2026-09-07

FrankenSQLite is pinned to **0.3.18**, up from **0.3.11** in v0.3.32. That
engine line carries the page-allocator EOF-growth double-grant fix (0.3.16,
the "page N double-referenced" corruption class recurring on v0.3.32 in
GH#278), the GH#402 post-commit checkpoint rescan fix (0.3.14), and 0.3.18's
rowid-seek planning for parameterized `rowid IN (?, …)` lists, GID-aware
namespace-sidecar modes, and fail-closed byte-neutral read-only WAL readers.
SQLModel 0.4.0, Asupersync 0.4.9, and FastMCP 0.7.1 remain pinned to the
compatible runtime stack. The portable binaries include lexical search.

### Known issues

- FrankenSQLite 0.3.18 still reproduces the tracked bound-UPDATE persistence,
  ADD COLUMN catalog-normalization, and foreign SQLite WAL-reader close/write-loss
  probes. Those engine defects remain open. Validation results and limitations
  accompany the release.

- **Container-history correction, 2026-09-08:** this entry previously said
  GHCR was frozen at v0.3.13. The retained pre-v0.3.34 registry inspection
  reported v0.3.30; it does not establish when that image was published.
  The [v0.3.34 release](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.34)
  subsequently published and verified matching amd64/arm64 images through
  DSR/fleet tooling. The old frozen-image warning is no longer current.

### Security

- **`am self-update` now verifies the signed release manifest (GH#292).** The
  updater used to compare the archive against an unsigned `SHA256SUMS`
  fetched from the same place as the archive, which is weaker than the
  installer's trust model and than "Downloaded and verified" implied. It now
  downloads `SHA256SUMS.minisig` as well and verifies it over the exact
  manifest bytes with a pure-Rust minisign verifier (ed25519 + BLAKE2b, no
  `minisign` executable required) against the maintainer release key embedded
  in the binary (id `1BBD79B28BF718D0`, the key pinned in the installers).
  Only an authenticated manifest is consulted for the archive digest. A
  missing signature, a tampered manifest or trusted comment, an unknown
  signing key, or a checksum mismatch aborts the update before any binary is
  replaced. The trusted key set is a list so a future key rotation can trust
  old and new keys across a transition. Debug builds accept
  `AM_SELF_UPDATE_MINISIGN_PUBKEY` for the mocked E2E suite; release builds
  refuse to run the updater when that variable is set.

### Added

- **Small archive-ahead deltas are applied in place instead of rebuilding the
  mailbox (GH#284).** When the Git archive is a few messages ahead of a
  canonically healthy database, startup used to reconstruct the entire
  mailbox into a candidate and promote it, which on a large mailbox was a
  full rebuild for a one-row difference and could trip the promotion guard
  for unrelated reasons (GH#271). The pool's archive-ahead reconcile and the
  cli startup self-heal now first ingest only the missing archive messages
  (with any project or agent rows they need) through the runtime engine in
  one transaction on the live file, reusing the reconstruct's importers and
  its canonical-id free-slot checks. The path refuses without writing when
  the delta is not the simple case: more than
  `AM_ARCHIVE_DELTA_APPLY_MAX_MESSAGES` missing messages (default 64, `0`
  disables), an archive file that does not parse, or a canonical id already
  held by a different live message; those cases still reconstruct.
- **`resource://tooling/recent/{window_seconds}` returns real activity.** The
  server's tool dispatch wrapper now records every finished call (tool,
  `project_key`, `agent_name`, latency, ok/error/rejected) into a bounded
  in-memory ring of the last 512 calls, and the resource reads that ring:
  `?agent=` and `?project=` filter by exact argument value, `?limit=` caps the
  entries (default 100), `format=json` stays a no-op, anything else is
  refused with `InvalidParams`, and a window outside 1..=604800 seconds is
  refused instead of silently returning nothing. The ring is per process and
  not persisted across restarts. Previously the resource parsed its
  parameters and always returned `count: 0` (br-ciwph). The Python-parity
  fixture case now pins the filter semantics (an unknown agent yields no
  entries) instead of the old always-empty result.
- **The seven `?{query}` aliases of the static tooling and config resources
  refuse unsupported parameters.** `resource://config/environment`,
  `tooling/directory`, `tooling/schemas`, `tooling/metrics`,
  `tooling/metrics_core`, `tooling/diagnostics`, and `tooling/locks` used to
  parse the query and discard it. They now accept only the documented
  `format=json` and return `InvalidParams` naming the offending key for
  anything else, so a caller passing `?project=` learns it did nothing.
  `resource://tooling/schemas?cluster=<name>` is the one real filter: it
  narrows the schema map to that cluster and refuses unknown cluster names
  with the known list. `tooling/metrics` and `tooling/metrics_core` keep
  accepting `?window=<seconds>` (their counters are cumulative since process
  start) and now report it back as `window_seconds` with
  `window_applied: false` and a note pointing at `tooling/recent`, instead
  of dropping it silently.

- **`am robot handoff --max-seconds <n>` (default 20) with honest partial
  output.** The dashboard used to run one `messages LEFT JOIN
  message_recipients` aggregate per in-progress bead; FrankenSQLite executes
  that join as a whole-table nested loop, so on a 40k-message mailbox the
  command produced no output inside a 600 s timeout. The mail state is now
  gathered in two batched, join-free `IN (...)` lookups with the exact
  `LEFT JOIN` semantics reproduced in Rust (proven against the old SQL as an
  oracle), the `.beads/issues.jsonl` parse skips non-`in_progress` records
  before decoding them, and a wall-clock budget stops the enrichment loop
  with `summary.scanned` / `summary.truncated_by_budget` plus a warn alert
  instead of hanging. Measured on the reference mailbox (16 projects, 697
  agents, 40,422 messages, 66 in-progress beads): 0.30 s end to end.
- **`am doctor capabilities --json` and `am doctor triage --json` are
  accepted.** Both outputs were already JSON, but the flag the agent handbook,
  AGENTS.md, and `triage.capabilities_url` all advertised was a usage error.
- **Real MCP descriptions for `install_precommit_guard` and
  `uninstall_precommit_guard`.** Both tools shipped with an empty
  `description`, so every MCP client listed them without any guidance.
- **The doc-drift guard now pins the `am doctor` verb count, the `am robot`
  subcommand count, and the TUI theme count** straight from the clap tree and
  `NAMED_THEME_COUNT`, so README/AGENTS tables can no longer drift from the
  shipped CLI surface the way they had (8 documented doctor verbs of 28,
  robot counted as 16/17/18, 5 themes of 42).

- **`am doctor vacuum` — supported in-DB reclaim for orphaned pages (GH#289).**
  An archive reconstruct could leave the promoted database with a majority of
  its pages orphaned (`Page N: never used`, `freelist_count=0`) — pure
  space-accounting waste with no supported way to reclaim it, so a successful
  recovery ended in a permanently unhealthy-looking mailbox. The new verb runs
  the same supervised-owner protocol as `repair` (drain first, `--take-ownership`
  for provably dead owners, `--allow-live-owner` escape hatch), VACUUMs and
  ANALYZEs the mailbox in place, and reports before/after page counts and the
  typed integrity class. `--dry-run` previews read-only (allowed while a live
  owner holds the mailbox); structural damage refuses the vacuum and routes to
  `reconstruct` instead.

- **Typed integrity classes in doctor health/triage (GH#286).** `am doctor
  health` and `triage` reported one identical P0 "needs reconstruct" verdict
  for a database with only leaked/orphaned pages (every b-tree and index
  intact, every row readable) and for genuine structural damage, so alert
  rules were either permanently noisy or blind. Integrity-check failures now
  classify as `leaked_pages_only` / `index_only` / `structural` (with
  `leaked_pages`, `structural_errors`, and `first_structural_error` fields on
  the triage finding). Leaked-pages-only reports as a distinct **degraded**
  P2 finding (`live-mailbox-leaked-pages`) recommending `am doctor vacuum`,
  and `am doctor health` exits 0 for it; structural damage keeps the P0
  reconstruct verdict, now annotated with the class counts.

### Fixed

- **Windows snapshot readers use the existing SQLite path encoder.** Canonical
  temporary paths contain a `\\?\` prefix; directly interpolating them into a
  SQLite URL left an extra leading slash in the parsed filesystem path. Inbox,
  search, product, and ATC snapshot pools now use `sqlite_url_from_path` to open
  the intended private database.
- **Health-verdict caching compiles on Windows and retains real file identity.**
  The metadata stamp now uses Windows volume and file-index information instead
  of unconditionally importing Unix APIs. Missing identity declines reuse.
  A native Windows regression checks that replacement invalidates the stamp
  even when the replacement has the same size and modification time.
- **Offline CLI commands drain queued archive writes before process exit.**
  Ordinary sends previously returned success with a persisted SQLite row but
  could exit before writing its archive artifact. CLI shutdown now drains the
  existing write queue and commit coalescer. Contact-handshake welcomes also
  drain while retaining the macro's mailbox mutation locks. The real workflow
  checks ordinary sends and welcomes against SQLite and archive files after
  their CLI processes exit.
- **Read and acknowledgement replies require actual stored integer receipts.**
  Suppressed writes return an error and roll back inbox statistics instead of
  inventing a timestamp or leaving an idempotent success record. Real-engine
  trigger coverage exercises read, acknowledgement, and acknowledgement of an
  already-read message.
- **Synchronous inbox-stat rebuilding uses the existing primary-key JOIN.**
  Empty inboxes, orphan recipients, pending acknowledgements and rollback
  semantics remain covered by eight real-engine regressions. No measured
  performance improvement is claimed.
- **The allocator regression returns its only pooled connection before the
  next message creation.** This removes a test-owned acquisition deadlock
  while retaining the durable sequence and shared allocator assertions.

- **Reconcile-on-read converges after healing a prior-generation reservation
  artifact (GH#311 follow-up).** The reservation read path resolved a row's
  archive artifact with the generation-blind `find_reservation_artifact`,
  whose tie-break among stamped names is the lexicographically smallest. Once
  a foreign-only row had been healed by re-emitting it under the live
  generation, both `id-<id>-g<foreign>.json` and `id-<id>-g<live>.json`
  coexisted and — whenever the superseded token sorted first — every later
  `file_reservation_paths` call resolved the foreign artifact again, rewrote
  the identical live artifact and enqueued another archive commit. The active
  and released healers now read through the generation-aware
  `read_project_archive_reservation_for_generation` (live-generation or legacy
  artifact first, blind fallback only when that is the row's sole coverage),
  so the second read resolves the healed artifact and the heal stops.
- **The reservation parity fixer reconciles the artifact the detector flagged,
  never prior-generation history (GH#311).** `am doctor fix --only
  fm-db-state-files-reservation-db-archive-parity` resolved the archive
  artifact to rewrite with the generation-blind `find_reservation_artifact`,
  which prefers *any* `id-<id>-g<generation>.json` — including debris from a
  superseded DB generation that the detector had explicitly excluded from
  comparison. With a released live row, a stale legacy `id-<id>.json` and a
  foreign-generation artifact sharing the id, one pass rewrote the foreign
  artifact's `released_ts` representation, left the legacy artifact unchanged
  and reported `actions_taken: 1` while the drift persisted. The parity report
  now carries the `live_generation` the detector attributed artifacts against,
  and the fixer (release rewrite and GH#167 collision quarantine alike)
  resolves through the new generation-aware
  `find_reservation_artifact_for_generation`: current-generation or legacy
  artifact only, foreign artifacts left byte-identical, and an explicit skip
  when the flagged file cannot be identified unambiguously (an unseeded
  generation with several stamped candidates). A legacy-named artifact whose
  embedded `db_generation` is foreign is refused the same way. Regression
  coverage: released row + stale legacy + foreign stamped id → only the legacy
  artifact changes, the foreign bytes are identical, and the second detector
  pass is clean.
- **`am doctor fix --only <fm-id>` exits with the envelope's `exit_code`
  (GH#311).** The JSON envelope already reported `ok: false, exit_code: 1`
  when findings survived the fix, but the process exited 0, so shell callers
  had to parse the JSON to notice. The process now exits `1`
  (`findings_present_no_fix`: findings remain, nothing mutated) or `2`
  (`fix_partial`: actions taken, findings remain) per the published
  `am doctor capabilities` exit table; `--dry-run` and a clean post-fix
  detection still exit 0. Documented in `--help` and the robot handbook.
- **Pane identity lookups run on the caller's tmux server, not the daemon's
  (GH#310).** tmux pane ids are only unique per server. The `am` CLI sent only
  `X-Tmux-Pane: %N` and the `serve-http` daemon queried `%N` on its own
  ambient tmux, so a caller under a different server (a `-L`/`-S` socket, an
  orchestrator's private tmux) whose `%N` collided with a pane on the daemon's
  server got a *verified* identity binding for the wrong pane; a
  non-colliding id merely degraded to `legacy-unverified`. The CLI now also
  sends `X-Tmux-Socket` (the first `$TMUX` field, validated to an absolute,
  bounded, CR/LF/NUL-free path — malformed values omit the header rather than
  failing the request), the daemon validates it and injects it as the
  transport-owned `tmux_socket_path` argument of the identity tools (any
  body-supplied value is discarded over HTTP), and every pane-facts query —
  registration, `macro_start_session` reuse, lifecycle authentication,
  `resolve_pane_identity`, bare/composite normalization and the GH#252
  live-holder check — runs `tmux -S <socket>` when present. Without `$TMUX`
  nothing changes.
- **Canonical schema init no longer fails on a pre-v27/v28 database.** The
  CLI ran the whole base DDL blob before migrations, so on a Python-era or
  pre-v27/v28 mailbox it created `idx_messages_project_topic` and
  `idx_agents_project_active` before the v27/v28 migrations could add
  `messages.topic` and `agents.retired_at`, and stopped with "no such
  column". The migration ledger already defers those two derived index
  statements behind their column migrations; canonical init now executes
  the base DDL without them
  (`schema::init_schema_sql_base_deferring_column_dependent_indexes`) and
  the deferred migrations create the indexes once the columns exist. The
  base DDL and the recorded migration ids are unchanged.
- **Automatic SQLite-family cleanup drains writers before it opens the
  recovery-breaker election file.** A cleanup refused because this process's
  writers did not drain left a `<db>.am-recovery-breaker.lock` beside a
  family it never touched. The tripped-breaker refusal stays first as a
  pure read, the writer drain runs next, and only then does admission open
  the election lock and re-evaluate the breaker under it.
- **ATC explain and simulate validate a source before taking the mailbox
  activity lock.** Both readers acquired the shared SQLite activity lock
  first, so pointing them at a file that is not a database left a
  `<db>.activity.lock` artifact beside it. The metadata and header checks
  now run before the lock, through a no-follow descriptor that stays open
  until the read connection has closed.
- **The startup dashboard lists agents from a degraded or pre-v28 mailbox.**
  Its agents query referenced `agents.retired_at` and the deregistration
  ledger unconditionally, so a database lacking either returned no agents
  at all; the query now includes each filter only when the schema has it.
- **The CLI's explicit project lookup no longer attaches a distinct path to
  a slug-colliding project.** The database human-key lookup gained a
  stable-slug fallback for absolute keys (so reads find the row
  `ensure_project` would reuse), which silently defeated the identity guard
  in `get_project_record`: `am products link --project /x/repo/a/b` resolved
  the registered `/x/repo/a-b`, and a case variant of a registered path
  resolved on a case-sensitive filesystem. The lookup is now layered
  (`queries::get_project_by_human_key_exact` without the fallback, and
  `get_project_by_human_key` with it); the CLI's explicit lookup uses the
  exact layer.
- **Doctor salvage considers a backup the runtime engine wrote.** Salvage
  candidate discovery reused the restore rule that requires a standalone
  main file, which excluded a `.bak` carrying its FrankenSQLite namespace
  pair; the current database's failure was then reported as the only
  candidate. Salvage reads through a private canonical copy, so only
  journal/WAL companions disqualify a candidate now
  (`pool::sqlite_salvage_read_candidates`).
- **Archive save and share export read a family whose live open is refused
  for a damaged sidecar.** When the guarded live open refused a mailbox for
  a recovery-classified sidecar (truncated or header-only WAL, stale SHM) and
  no archive authority existed, the command failed. The snapshot source now
  falls back to a private no-follow copy of the whole family, settled and
  read through canonical SQLite; the live family is never opened, written,
  or cleaned.
- **Backup restore lands again when a sidecar slot holds junk.** A directory,
  device, FIFO, or symlink squatting in the live family's `-wal`, `-shm`,
  `-journal`, or namespace slot made `am doctor restore` (and every other
  recovery promotion) fail with "source is missing or its SQLite family
  contains a non-regular object": the recovery receipt stages the source
  generation before promotion and is deliberately fail-closed on a
  non-regular family member. Promotion now retires such objects by rename
  (the usual `<sidecar>.corrupt-<timestamp>` quarantine name, never deleted)
  before the receipt looks, while regular sidecars stay in place for the
  receipt to account for.
- **The pre-commit guard no longer honors a superseded foreign-generation
  reservation artifact (GH#299).** After a mailbox rebuild the archive can hold
  `id-<id>-g<old>.json` with `released_ts: null` from the previous database
  generation next to `id-<id>-g<current>.json` released under the current one.
  The guard treated the old artifact as an active reservation and refused
  unrelated commits until its `expires_ts` passed (100+ ids on one recovered
  archive). A same-id released artifact from another generation that is at
  least as recent now supersedes the unreleased twin; an old-generation
  artifact with no released twin stays active. `am doctor archive-normalize`
  already quarantines foreign-generation artifacts when it can read the
  live database's generation; when that diagnostic open is refused or the
  database carries no generation it now says so (a warning and a
  `reservation_artifact_detection_skipped` list in `--json`) instead of
  reporting zero reservation actions as if there were nothing to do.
- **Doctor's file-sanity failure says which probe failed (GH#300).** The
  staged health probes answered "unhealthy" without a reason, so
  `am doctor check` reported an opaque `possible corruption` and recommended
  stop-and-reconstruct. Each probe branch now records its reason (the primary
  engine's leading integrity rows, the canonical compatibility probe's error,
  a failed open, a missing or non-regular family member), the staged probe
  re-keys it under the live path and marks it as a private-copy probe, and the
  doctor detail includes it with a pointer to confirm with `am doctor health`
  before reconstructing. `health_check` also lists every input behind its
  `health_level` (`health_level_contributors`: verdict roll-up, live
  pressure, archive lag, coalescer tail latency, deleted executable), so a
  red top level that no decomposed verdict explains is attributable instead
  of looking like flapping aggregation.
- **Auto-registered recipients get an archived profile, and the
  `send_message` description says so (GH#301).** A send to an unregistered
  recipient in the same project auto-registers a placeholder agent
  (program/model `unknown`) when `MESSAGING_AUTO_REGISTER_RECIPIENTS` is on and
  the registration proof gate is off. The placeholder was DB-only, so DB and
  archive agent inventories drifted by one and a reconstruct could not recreate
  it. The same profile shape `register_agent` archives is now written for it,
  and the tool description no longer claims unknown recipients fail fast.
- **`am` reads no longer refuse a mailbox that lacks FrankenSQLite namespace
  sidecars (br-vhxdc).** The CLI's live read-only opener (startup banner,
  pre-open health probe, sync mailbox reads, doctor source selection, robot
  mailbox and attachment reads, migration format detection, agent-start
  reservation checks) now goes through the engine-dispatching guarded opener:
  FrankenSQLite when the family carries its namespace pair, canonical
  SQLite's true read-only flags otherwise. A mailbox last written by canonical
  SQLite, restored from a `.bak`, or produced by archive reconstruction was
  previously refused with "a complete pre-existing namespace sidecar pair is
  required". The schema, health, project, and timestamp-format probes on
  those paths are generic over the connection engine.
- **Database-path policy sees the configured spelling again.** Since the
  mailbox-identity work, the shared path helpers the cli and the server
  used for opening and validating the database returned the frozen identity
  (symlinks followed, relative spellings anchored to the current directory),
  so the startup probes' "must not be a symlink" checks and the cli's
  regular-file checks were validating the resolved target instead of what
  the operator configured, and explicit relative spellings were rewritten.
  `ResolvedMailboxSqlitePath` now carries `selected_path` (spelling after
  only the legacy absolute fallback) beside `canonical_path` (identity), and
  the cli runtime resolver and the server URL resolver use the spelling.
  Registry keys still use the identity. The pool likewise freezes the
  configured storage-root spelling beside its identity and hands the
  spelling to archive recovery and reconcile, so a symlinked storage root is
  refused as archive authority again instead of being followed to wherever
  the link points.
- **`DATABASE_POOL_TIMEOUT` means seconds everywhere (GH#245 follow-up).** The
  tool-call pools parsed the variable as milliseconds while the server
  readiness path and the operator runbook treated it as seconds, so
  `DATABASE_POOL_TIMEOUT=30` gave every tool-call pool a 30 ms acquire wait.
  Both paths now share one interpretation: seconds, with values of 1000 or
  more read as milliseconds so a setting that followed the old code comment
  keeps its meaning. The runbook default is corrected to the shipped 10 s.
- **`am doctor` reads a resting WAL family without touching it (br-s9d8a).**
  A database left with WAL/SHM sidecars by a canonical or Python-era writer
  and no live owner could not be read by the guarded read-only canonical
  opener: WAL recovery needs a writable SHM, the read-only SHM policy turned
  the open into SQLITE_CANTOPEN, and because the open was lazy the failure
  surfaced only on the first query, so no fallback ever ran. `am doctor
  health` reported a healthy mailbox as "Database open probe failed" and
  the fixers' read-only probes declined. The opener now probes eagerly so a
  refusal is an open error; a family with no WAL and no SHM is opened
  `immutable=1` (no locks, no sidecars created beside it); and both the
  doctor's canonical source selection and the explicit-offline candidate
  fall back to the same private staged copy the health probe uses, which
  applies the WAL inside the copy and leaves the source bytes alone.
- **Startup self-heal can diagnose index-only corruption again instead of
  reconstructing from the archive.** Recovery admission arms the durable
  circuit breaker with a provisional failure before an attempt runs. The
  FrankenSQLite guarded opener already let the attempt's own read-only
  probes pass through that arming, but the offline canonical opener did not,
  so every canonical probe issued from inside the admitted attempt (the
  index-only REINDEX classifier and the double-probe cross-check) was refused
  as "recovery-breaker state records 1 failed attempt(s)". The in-place
  REINDEX fast path (br-mdfpz, the fix for the nine-day crash loop on the
  csd host) therefore never fired under startup self-heal and every
  index-only case fell through to archive reconstruction. The canonical
  opener now consults the same admission guard; outside the attempt the
  armed breaker still refuses.
- **`AM_RECOVERY_BREAKER_MAX_CONSECUTIVE_FAILURES` and
  `AM_RECOVERY_BREAKER_COOLDOWN_SECS` are read through the same process-env
  layer as every other `AM_*` knob.** They were read with a raw
  `std::env::var`, so values supplied through the configuration override
  layer were ignored.
- **`sqlite:` URL contract written down and the tool-metrics worker follows
  it (br-z73au).** The three-slash form names an absolute path, the same as
  four slashes; a working-directory-relative database must be spelled
  `sqlite:///./x.sqlite3` or `sqlite://x.sqlite3`. A missing relative target
  is never replaced by an absolute file that shares its suffix; only a
  relative file that exists but is unhealthy next to a healthy `/<same>`
  triggers the legacy absolute fallback. The contract is documented on the
  parser and in the operator runbook. The tool-metrics persistence worker
  used to be tested against the opposite expectation (adopt the absolute
  file); it persists into the runtime's database, and its test now says so.
  Seven fixtures that spelled relative targets with three slashes now use
  the explicit form, and two search-side tests are renamed to describe the
  behaviour they actually pin.
- **Startup no longer pays the staged FrankenSQLite health check three times
  (br-eru3j).** Every staged health probe copies the SQLite family into a
  private tempdir and runs the FrankenSQLite quick check on the copy; on a
  163 MB mailbox that check alone takes 8-13 s under fsqlite 0.3.14, and a
  server start ran it for the startup integrity probe, the pool-init probe,
  and the first `health_check` within seconds of each other (measured
  `initialize` 16-19 s, first tool call 8 s). A healthy verdict is now kept
  for 30 s keyed by the family's metadata (main file device/inode/length/
  mtime, WAL/journal/cert length+mtime, shm and namespace sidecar
  presence+length) and reused while nothing changed, so the check runs once
  per start. Any write invalidates it, unhealthy verdicts are never kept, and
  `AM_HEALTH_VERDICT_REUSE_SECS=0` disables the reuse (max 600). The
  per-validation-unit thread storm inside fsqlite's quick check itself is an
  upstream defect and remains.
- **A healthy live database keeps serving when its archive-ahead reconcile
  fails (br-bgwj1, br-plksu).** Startup and pool initialization reconcile a
  healthy primary against an archive that is ahead of it by rebuilding a
  candidate from the archive and promoting it. When that reconstruction or
  promotion failed (a recovery-receipt refusal over duplicate reservation
  artifacts, a writer that would not drain, an unwritable directory), the
  error propagated out of the integrity probe and the process exited 1 into
  a systemd restart loop, even though the live database had just passed its
  health check. The failure is now caught at the reconstruction step: if the
  primary is still healthy afterwards the server keeps serving it, the drift
  is recorded as pending for the periodic retry and `am doctor health`, and a
  warning names the retry path (`am doctor reconstruct --yes`). Only a
  primary that is no longer healthy after the attempt still fails startup.
  Policy refusals that run before the reconstruction (read-only intent,
  symlinked paths, a tripped breaker, a live owner) are unchanged and stay
  fatal.
- **A failed archive-drift reconcile no longer arms the recovery breaker
  (br-plksu).** The drift reconcile of a healthy primary now runs under the
  mutation-only admission (it still refuses to run concurrently with a real
  recovery) instead of the outcome-recording admission, so its failures
  cannot count toward tripping the breaker against a database that was never
  unhealthy. Regression tests cover both behaviours.

- **Read-only diagnostics can open a database that was never
  Franken-admitted.** Every read-only consumer (mailbox inventory, the
  startup consistency probe, the integrity and schema-population verdicts,
  the archive verifier, the reconstruction message-id inventory, the live
  salvage export, `am doctor vacuum` statistics and the doctor integrity
  classification probe) called the bound FrankenSQLite opener directly,
  which requires the `-fsqlite-ns-gate`/`-fsqlite-ns-use` pair. A family
  last written by canonical SQLite, restored from a `.bak`, or produced by
  archive reconstruction has no such pair, so every one of those paths
  failed with "a complete pre-existing namespace sidecar pair is required"
  and, in particular, archive-ahead recovery of a reconstructed primary could
  never reconcile. `pool::open_guarded_read_only_sqlite_file` now inspects
  the namespace pair once and dispatches: complete pair → the same
  FrankenSQLite opener, no pair → canonical SQLite's true read-only flags, a
  half pair → an explicit refusal. Neither engine's own refusal paths are
  bypassed, and a family that changes engines mid-admission gets exactly one
  re-dispatch. The live-salvage materializer and the proactive-backup export
  materialize a sidecar-less source through canonical SQLite (source bytes
  untouched) instead of refusing it.
- **A restored or reconstructed primary no longer carries the replaced
  generation's FrankenSQLite namespace records.** Promotion quarantined the
  old journal/WAL/SHM companions but left `-fsqlite-ns-gate`/`-fsqlite-ns-use`
  beside the new bytes, so the strict read-only opener refused the promoted
  family ("namespace record names a different database generation") and the
  post-restore archive reconcile failed. The namespace pair is now retired by
  rename with the quarantined generation (never unlinked); the runtime's next
  writer-capable open re-admits the family. A salvage source whose main file
  is shorter than the SQLite header is classified as corruption, so recovery
  degrades to an archive-only rebuild instead of blocking on it.
- **`am doctor` chooses its diagnostic source by namespace authority, and
  `am doctor reconstruct` can salvage the current database.** A family
  without a FrankenSQLite namespace pair is opened directly by the offline
  canonical opener (a physical proof); only a Franken-admitted family goes
  through the guarded logical snapshot, whose verdict is by design at most
  "inconclusive" about the physical b-tree. The doctor's private `VACUUM
  INTO` snapshot is neutralized (namespace records retired, WAL folded)
  before the private-salvage validators see it, and the full-integrity
  validator checks a Franken-admitted quarantined artifact through
  FrankenSQLite instead of refusing a cross-engine open. The HTTP readiness
  probe, the integrity-guard cross-count and the tool-metrics observer use
  the same dispatching opener, so readiness after an archive-backed reconcile
  no longer fails with the namespace-pair refusal. A symlinked storage root
  is never archive authority for the pre-init reconcile, matching the
  startup probe and reconstruct.
- **The Config-level default-archive guard no longer panics under
  cargo-nextest.** The refusal added for br-99aih fired whenever a test
  merely constructed a `Config` from the ambient env under a harness marker,
  which under nextest (the release gate, which exports `NEXTEST_RUN_ID` into
  every test process) failed hundreds of unit tests that never touch the
  archive. `Config::from_env` is back to a warning with guidance
  (`AM_STRICT_HOME_STORAGE_GUARD=1` upgrades it to a panic); the fail-closed
  protection is the storage crate's archive funnel, which still refuses to
  initialize the operator's real archive from any test harness.
- **`am doctor health` / `triage` no longer report a false P0 "cannot open
  database, reconstruct" on a healthy live mailbox.** The doctor's canonical
  diagnostic source had two branches: a `VACUUM INTO` snapshot through the
  read-only FrankenSQLite connection, and a cross-engine canonical open that
  is refused outright for any Franken-admitted family (the `-fsqlite-ns-*`
  sidecars every live mailbox carries). When the snapshot failed on a hot WAL
  the composite error was truncated to 160 characters and the verdict was
  "reconstruct". The doctor now has a third source — the same byte-neutral
  staged family copy `am robot health` already used for `db_file_sanity`,
  opened read-write on the private copy so WAL frames recover — and the
  refusal detail keeps both underlying causes readable. Verified on the
  reference host: the P0 vanished and the doctor reported the mailbox's real
  reservation-parity drift instead.
- **Recovery no longer poisons itself (br-plksu).** Automatic recovery
  admission arms the durable recovery breaker with a provisional failure
  record before running the attempt; the attempt's own live-salvage
  read-only open then refused itself because the breaker was "nonclean",
  recorded a real failure, and readiness crash-looped a healthy database
  until an operator hand-cleared the sidecar. The Franken read-only preflight
  now recognizes an open issued from inside its own admitted recovery
  attempt and proceeds (unrelated readers are still refused).
- **`am doctor drain` / `locks` no longer count a transient read-only CLI
  reader as a second mailbox owner.** Ownership is now decided by an
  exclusive activity lock or a `serve-*` command line; processes that merely
  have the database file open are reported as readers. Previously a
  concurrent `am robot handoff` flipped the verdict to split-brain /
  unsafe-to-touch and blocked every supervised repair.
- **Workspace tests can no longer write into the live default mailbox
  archive (br-99aih).** Thirteen tests overrode only `XDG_DATA_HOME` while
  the legacy `$HOME/.mcp_agent_mail_git_mailbox_repo` branch wins whenever it
  exists, so on any host that has run the daemon they wrote junk projects
  into production and later triggered an archive-ahead reconcile. The
  storage crate's archive-root funnel (every archive write passes through
  it) now refuses to initialize the default root from any cargo / nextest /
  insta harness (escape hatch `AM_ALLOW_HOME_STORAGE_ROOT=1`),
  `Config::from_env` warns with guidance under the same predicate, a shared
  `with_isolated_default_storage_root_for_test` helper redirects
  `HOME`/`XDG_DATA_HOME`, and the leaking tests use it.
- **`am robot metrics` no longer prints zeros from the CLI's own process
  counters.** It reads `resource://tooling/metrics` from the running server
  (which now carries per-tool latency) and labels the payload
  `source: "live-server"`; without a reachable server it reports
  `source: "local-process"` with an explicit alert instead of fabricated
  numbers.
- **Archive-ahead recovery could never promote a live-salvaged candidate.**
  `materialize_live_franken_salvage` ran `VACUUM INTO` through the guarded
  FrankenSQLite source connection, which left `-fsqlite-ns-gate` /
  `-fsqlite-ns-use` namespace sidecars beside the process-private artifact;
  every downstream validator opens that artifact through the guarded
  canonical opener, which refuses any Franken-admitted path outright, so the
  salvage always failed validation with `refusing an archive-only candidate
  because DB-only coordination state could be lost`. The residue is now
  retired (renamed, never deleted) inside the private snapshot directory
  before validation. This is the single root cause behind ~23 deterministic
  test failures on main (the `*_uses_archive_snapshot_when_live_db_is_stale`
  and doctor-reconstruct salvage families).
- **Recovery receipts no longer wedge on a source that cannot even be
  staged.** When the primary is not a readable SQLite file — exactly the
  shape recovery runs for — staging the source-neutral family copy fails with
  a corruption verdict (`file is not a database`), and
  `collect_recovery_receipt_evidence` turned that into a hard
  `source generation health staging` refusal, so no backup or archive
  candidate could ever promote. A corruption-class staging failure now
  attests the source as unverified (the same outcome an unreadable source
  already got when staging succeeded); environmental failures (ENOSPC,
  EPERM, a non-regular family member) stay fail-closed. Root cause of ~20
  deterministic `restore/staging/reconstruct` test failures on main.
- **`search_index_generation.db_identity` no longer leaks the internal cache
  namespace** (`utf8:<path>@<gen>`); operator surfaces show
  `<path>@<generation>` while process-global caches keep the discriminator.
- **Tool input-schema parity understands nullable type arrays.** fastmcp
  0.7.1 deliberately publishes `Option<T>` parameters as
  `{"type": ["T", "null"]}` (GH#255 Python parity, CHANGELOG v0.3.31); the
  conformance comparator only read `type` as a string and reported 108
  "lost" parameter types across 29 tools. The comparator now normalizes both
  nullable spellings to the base type and still fails a property with no
  non-null type at all. The Python fixture is untouched.
- **The `mark_all_read` landing is finished:** the CLI mode matrix, the
  conformance audit baseline (45 tools = 38 compatibility + 7 Rust-native),
  the audit document table, and the error-code catalog (`AGENT_DEREGISTERED`,
  `AGENT_RETIRED`, `AUTHENTICATION_REQUIRED`, `INVALID_TOPIC`, all shipped
  in earlier releases) now agree with the live inventory.
- **Source builds pin the frankensearch sibling to the release commit.** The
  live `../frankensearch` checkout moved to asupersync 0.4.10
  (`Cx::is_cancelled` in frankensearch-quill) while fastmcp — including 0.8.1
  — still pins asupersync =0.4.9, which made the whole workspace uncompilable
  from a live sibling. `Cargo.toml`, `dist.yml`, `Dockerfile`, and
  `install.sh --from-source` now use a gated `../frankensearch-rel-0332`
  checkout at `FRANKENSEARCH_COMMIT`.
- **`deploy-pages.yml` no longer watches a leaked rch temp path**; it is
  dispatch-only with a `bundle_dir` input.
- **Docs match the binary:** AGENTS.md's doctor examples used flags the
  binary rejects (`am doctor --fix`, `--dry-run --fix`, `--json`); its
  dependency table named crates that are not in the workspace and a
  `DATABASE_URL` default that is not the default; README's family table
  listed 8 of 28 doctor verbs, 17 of 19 robot subcommands, and 5 of 42
  themes, and claimed hybrid search for release binaries that ship the
  lexical tier only. VISION.md carries dated reality notes for the two
  claims the code contradicts (C SQLite is statically bundled for
  verification cross-checks; tool-prose parity is Rust-owned, not gated).

- **Doctor advice consults the recovery breaker before recommending
  reconstruct (GH#287).** `triage` recommended `am doctor reconstruct
  --dry-run` while the recovery-breaker sidecar `am` itself wrote recorded
  that reconstruct fails deterministically on this mailbox. The reconstruct
  finding (and its planned action) now carries `blocked`, `blocked_reason`,
  and `blocked_since` from the breaker record, and `am doctor health` prints
  the recorded failure next to the advice, so operators and agents stop
  looping on a known-failing command.

- **Integrity guard fingerprints standing defects and backs off repeat WARNs
  (GH#288).** The background guard re-warned the identical defect on every
  cycle (~23x/day for days) with no dedup, saturating journal-based alerting.
  Both the guard's detection WARN and the pool's "integrity probe and
  canonical SQLite both rejected the file" WARN now log the transition once,
  a "still standing since <ts>, N observations" reminder on a 6-hourly
  cadence, and everything in between at debug; a fingerprint change or a
  passing cycle re-arms the fresh WARN. When the recovery breaker records
  that the promised reconstruct is blocked, the guard message now says
  "recovery unavailable: …" with the recorded reason instead of promising a
  recovery that never runs.

## [v0.3.32](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.32) — 2026-09-01 **[Release]**

Recovery-operability release: the promotion guards learned to explain
themselves and to offer supported ways out, closing the operator dead-ends
reported in GH#271, GH#283, GH#284, and GH#285. The reservation stable-key
promotion fix was verified live: it promoted a real 2.7 GB cross-linked
production mailbox (16 projects / 658 agents / 40,386 messages, 0 parse
errors) that v0.3.31 refused.

### Added

- **`am doctor reconstruct --reseed-receipt-chain` (GH#283).** A structurally
  broken recovery-receipt chain (zero or multiple roots, broken link, fork,
  cycle, invalid self-hash) used to deterministically refuse every future
  promotion — including a fully valid archive candidate — with no supported
  way out, forcing operators into manual DB swaps that bypass every guard.
  The new flag (requires `--yes`; `--dry-run` previews the chain verdict
  read-only) quarantines the entire receipts directory by rename — never
  deletion — and lets the next promotion seed a fresh root. Refused when the
  chain verifies cleanly or an unfinalized promotion intent exists.

### Fixed

- **CLI no longer queues durable UNSENT artifacts for definitive server
  refusals (GH#285).** A daemon-proxied tool rejection arrives as the full
  legacy error envelope; the queueing classifier ran substring heuristics
  over that raw JSON, where a suggested recipient name or task description
  could satisfy the WAL-sidecar-corruption pattern — so an
  `INVALID_ARGUMENT` (bad recipient name) was recorded as
  `wal_sidecar_corruption` / `blocks_edits: true` and queued as an UNSENT
  artifact that could never replay successfully. Client-refusal codes
  (`INVALID_*`, `*_NOT_FOUND`, policy/cursor/token refusals) now never
  queue, and server-fault envelopes classify on the tool's own message text
  instead of the envelope payload.
- **Reconstruct promotion refusals now name the colliding reservations
  (GH#271).** "reservations produced N rows but only M unique stable keys"
  now appends the colliding stable keys (project, agent, path, lifecycle
  fields; up to 5 samples) so operators no longer have to inspect the
  refused candidate database by hand.
- **A corrupt source that cannot even be opened no longer vetoes promotion
  of a healthy archive candidate (GH#283 outage family).** The promotion
  gate's full-integrity probe ran against the settled private staging copy
  through a read-only canonical open; when the damaged main-file header
  still demanded WAL recovery, every probe form failed with "unable to open
  database file" and promotion refused because the source could not be
  classified at all. The probe now opens the private throwaway copy
  writable, letting canonical SQLite run recovery and return a real
  corrupt/healthy verdict (the authority path stays byte-untouched).
- **Robot snapshot caches now survive real poller cadences (GH#274).** The
  status/inbox/reservations/overview/agents caches required both a matching
  generation fingerprint AND an age under 500ms, so every poll on a
  seconds-to-minutes cadence paid the full multi-query rebuild even when
  the fingerprint proved nothing had changed. Generation-verified entries
  now live 30s by default (`AM_ROBOT_SNAPSHOT_TTL_MS` overrides); counts
  stay exact because the fingerprint is recomputed on every call.

## [v0.3.31](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.31) — 2026-08-31 **[Release]**

Durability-diagnostics release: the database layer learned to explain itself.
A dedicated corruption-forensics engine, connection-pool lease tracking, and
startup WAL preflight replace the previous "it is broken, good luck" failure
mode with reports that name the page, the lease, and the checkpoint that went
wrong. Also lands first-class Oh My Pi support and verifiable pane-identity
bindings (GH#252), and unsticks the container image, which had been frozen at
v0.3.13 and amd64-only since June (GH#256).

This is also the first release under the new installer trust model: releases
are authenticated by a minisign signature over `SHA256SUMS` made with a
maintainer-held key, replacing the GitHub-Actions Sigstore identity that no
new release could satisfy (GH#269 in the Python repo; acfs#365). See the
Security section below.

### Security

- **Installer trust model: mandatory minisign for v0.3.31 and later.**
  Releases are no longer built by GitHub Actions, so the installers' previous
  requirement — a keyless Sigstore bundle certified for the
  `dist.yml@refs/tags/<tag>` Actions workflow identity — had become
  unsatisfiable: v0.3.30 shipped without bundles and `install.sh` correctly
  failed closed on every host. For releases >= v0.3.31, `install.sh` and
  `install.ps1` instead require (a) the per-archive SHA-256 resolved from the
  release `SHA256SUMS` manifest AND (b) a valid detached minisign signature
  (`SHA256SUMS.minisig`) over the exact manifest bytes, verified against the
  maintainer release key pinned in the script (epoch 2, key id
  `1BBD79B28BF718D0`, shared with the frankensqlite release line). A missing
  `minisign` binary, manifest, signature, or checksum entry aborts the
  install; verification never degrades to checksum-only, and `--no-verify`
  semantics are unchanged. The Sigstore/cosign path is preserved intact for
  installing releases older than v0.3.31 — `cosign` is no longer required for
  current releases (which also sidesteps the unrelated Ubuntu 26.04
  packaged-cosign breakage). The trust anchor moved from "GitHub's CI
  identity for this repository" to "a signing key the maintainer controls";
  the model stays fail-closed. Details in `SECURITY.md`.

### Added

- **First-class agent lifecycle tools (GH#255).** The MCP surface now exposes
  `retire_agent`, `unretire_agent`, and `deregister_agent` with registration-token
  or verified-pane authorization. Retirement is reversible; deregistration is
  permanent for that identity. Both preserve message, reservation, and archive
  history, remove the identity from active rosters and new-message routing, and
  survive archive reconstruction, snapshot/export, legacy import, and restart.
  Retirement retries preserve the first durable timestamp atomically, including
  when requests race, until an explicit unretire transition occurs.

- **Durable message topics and project topic search (GH#259).** `send_message`
  now accepts a validated optional topic, replies inherit their parent's topic,
  and topic metadata survives SQLite migration, archive writes, reconstruction,
  snapshots, CLI/robot output, and TUI rendering. `fetch_inbox(topic=...)`
  performs exact case-insensitive recipient filtering, while the newly registered
  `fetch_topic` compatibility tool searches the whole project without allowing
  unrelated newer mail to displace matching rows before the result limit.

- **First-class Oh My Pi (OMP) support.** Agent detection now recognizes the
  `omp` connector and `oh-my-pi` alias, while setup writes OMP's native
  authenticated HTTP MCP shape to the project config and active-profile user
  config. Discovery, doctor repair, and the installer honor `OMP_PROFILE`,
  `PI_PROFILE`, `PI_CONFIG_DIR`, and default-profile `PI_CODING_AGENT_DIR`,
  enforce OMP's lowercase profile-name syntax, cover existing named profiles
  plus OMP's project-root fallbacks, and avoid following symlinked or invalid
  profile directories. Installer migration removes stale stdio/auth fields and
  canonicalizes OMP entries under `mcpServers`; every installer phase now
  shares the same bearer token. Pane identity parsing also treats `omp` and
  `oh-my-pi` as program names rather than agent names.

- **Verifiable pane-identity bindings (GH#252).** Per-pane identity files
  now hold a one-line JSON `PaneIdentityRecord` — `name` plus the tmux
  binding facts `session_name`, `pane_id`, `pane_pid`, `socket_path`,
  `written_at` — written through the same symlink-hardened path as before;
  legacy bare-name files still parse (as a record with only `name`), and
  unknown fields are tolerated on read. A binding is **live** iff
  `tmux -S <socket_path> display-message -t <pane_id>` reports the recorded
  `session_name` and `pane_pid` and a non-shell `pane_current_command`;
  any failing check, a gone server, or a missing socket file is **dead**.
  Resolution (`resolve_pane_identity`, `am agents resolve-pane`,
  `macro_start_session` reuse, the `X-Tmux-Pane` header path, the git
  guard) applies the adoption rule to every candidate in the existing
  lookup order: a live binding held by a *different* pane is never handed
  out (the lookup reports not-found so the caller mints a fresh name), a
  dead binding is adopted and its record atomically rewritten with the
  adopter's facts, and legacy/unverifiable files resolve under a
  conservative compatibility rule (kept as-is while the key pane runs an
  agent, adopted and upgraded to a structured record when it idles in a
  shell, returned untouched with no tmux context). Writers
  (`register_agent`, `create_agent_identity`, `write_identity`) populate
  the new fields and refuse to overwrite a verifiably live binding held by
  another pane (best-effort warn-and-continue for callers). The
  `resolve_pane_identity` tool response and `am agents resolve-pane` gain a
  `binding` field: `verified-live`, `adopted-dead`, or `legacy-unverified`.
  `cleanup_pane_identities` judges structured records by the same
  predicate — live bindings are never removed, dead ones are purged — while
  legacy files keep the live-pane-list rule; a process that cannot execute
  `tmux` treats structured records as unverifiable, and socket-gone records
  are purged only when tmux reports live panes on this host, so a stopped
  or unreachable tmux can never mass-purge identities.

- **Database corruption forensics engine.**
  `crates/mcp-agent-mail-db/src/forensics.rs` performs corruption detection and
  WAL inspection and writes structured reports under
  `<storage_root>/doctor/forensics/`, which `am doctor` surfaces by path so an
  operator (or an agent) can attach the evidence to a bug report instead of
  reconstructing it from logs.

- **Connection-pool lease tracking and acquisition metrics.** The pool now
  records per-lease ownership and timeout recovery, so a connection leak
  reports which lease outlived its budget rather than presenting as a generic
  acquisition timeout. Doctor diagnostics and the pool health check read the
  same counters.

- **Startup preflight WAL integrity checks.** Server startup validates WAL
  state before accepting traffic, and the health endpoints expose the result.

- **Backup rotation retention and atomic snapshot export.** Retention pruning
  is validated before it prunes, and snapshot export is atomic with boundary
  metadata recorded alongside the snapshot.

### Fixed

- **`am check-inbox` matches the daemon's view of the inbox (GH#269)** and the
  CLI gains an `am agents reap` verb (GH#275) for reclaiming dead agent
  identities without hand-editing state.

- **Backpressure health is classified from rolling queue-wait windows
  (GH#272)** instead of instantaneous samples, so a single slow acquisition
  can no longer flap the health verdict, and the KPI/metrics surfaces report
  the same windowed classification.

- **Reservation-scan SQL is computed in Rust and guarded against ledger
  anti-join regressions (GH#274).** The TUI poller's release-ledger joins no
  longer depend on SQLite schema variations, the duplicated reservation
  helpers were de-duplicated, and a regression test pins the anti-join shape.

- **`get_project_by_human_key` falls back to the stable slug (GH#267)** when
  the human key lookup misses, so renamed projects resolve consistently.

- **macOS builds compile again**: `rustix::fs::RawMode` is `u16` on Apple
  targets (libc `mode_t`) but `u32` on Linux, and the setup-file permission
  helper passed a `u32` straight through — Apple-target builds failed with
  E0308 after the rustix 1.1.x refresh. The permission bits are now narrowed
  explicitly (always <= `0o7777`, so the cast is lossless).

- **Archive reconstruction no longer lets salvage rows collide with archive
  identities.** Reconstruction and live WAL readiness were hardened, archive
  reservation identity now wins over a salvaged local row id, and
  archive+salvage lease dedup is pinned by test — this disproved the salvage
  hypothesis for the 881/873 reservation-parity field outage.

- **ATC hydration is bounded and fair for large recent populations (GH#258).**
  Liveness evaluation drains at most eight scheduled or policy-dirty agents per
  tick, deduplicates agents represented in both queues, preserves deterministic
  progress across a 940-agent cold start, and advertises an immediately due
  follow-up deadline while dirty work remains. This prevents a valid population
  larger than the 512-effect executor queue from being materialized in one
  multi-second burst. `am robot health` now also derives `health_level` from its
  aggregate probe verdict, so failed live-server probes cannot coexist with a
  misleading green headline; the former capacity-only signal remains available
  as `capacity_health_level`.

- **ATC no longer writes liveness-mail by default (GH#264).** The executor now
  defaults to `shadow` (including for missing or unknown configuration), so
  passive observation remains available but a fresh daemon cannot append
  ordinary `AirTrafficControl` messages or release reservations. Durable
  Canary/Live execution now requires an explicit executor-mode opt-in.

- **Linux release artifacts have a pinned portability floor (GH#262).** Both
  x86_64 and aarch64 GNU builds use pinned `cargo-zigbuild`/Zig tooling with a
  maximum glibc requirement of 2.28, verified from each packaged binary. Every
  release also publishes and executes the static x86_64 musl archive on Ubuntu
  22.04, and the signed release-envelope census fails if any of the six platform
  archives or their checksums are absent.

- **Legacy-import targets are reopenable by a fresh runtime process (GH#268).**
  The importer still performs canonical and FrankenSQLite validation before
  success, and its Linux regression now launches a distinct process to acquire
  the imported target's namespace gate and read the database. The runtime engine
  pin includes the namespace-lifecycle fixes needed for import followed by
  `serve-http` on the same storage volume.

- **Swarm writes now end at a real integrity/restart gate (GH#257).** The
  100-agent message burst and 30-second mixed read/write workload run a full
  integrity check with the writer pool live, drop every pooled connection,
  reopen the same file through a fresh pool, and run full integrity again. This
  gate also verifies independent durable message and recipient row counts on
  both sides of the restart, rather than treating a successful API return or
  integrity pragma alone as proof against lost writes. It is paired with the
  FrankenSQLite 0.3.11 line containing the pager, allocator, and autoindex
  hardening that postdates the affected 0.3.4 release; the historical field
  artifact itself was not reproduced in-tree.

- **The published container image is unstuck (GH#256).** `ghcr.io` had served
  nothing newer than `v0.3.13` since June, and the `latest` index carried a
  single amd64 manifest — arm64 hosts had no image at all. The Dockerfile was
  cloning ten sibling repositories to satisfy `[patch.crates-io]` entries that
  the 2026-08-22 registry adoption had already removed; only two out-of-tree
  `path` dependencies remain (`frankensearch`, `beads_rust`) and the clone list
  now matches them exactly. A drift guard runs after the source clone: it reads
  every `path = "../…"` out of `Cargo.toml` and fails the build naming any
  sibling that was not cloned, so the next time that invariant breaks it breaks
  loudly instead of surfacing as `No such file or directory (os error 2)` deep
  into a cargo build.

- **Installer shares one bearer token across all setup phases**, instead of
  minting a fresh token per phase and leaving earlier phases pointing at a
  credential the server no longer honors.

- **OMP config discovery hardening**: symlink handling and header
  reconciliation no longer follow symlinked or invalid profile directories.

- **Trusted macOS system directory aliases** are accepted in real-directory
  checks, fixing spurious failures on `/tmp` → `/private/tmp` style aliases.

### Changed

- **Rust is now the conformance authority.** The legacy Python behavior fixture
  remains a supported client/migration contract, but its default runner now
  requires the recorded object fields and values rather than whole-object byte
  equality. Additive Rust response fields are accepted; arrays remain exact,
  missing or changed legacy fields still fail, and Rust-native goldens remain
  exact. This prevents the frozen `legacy-python@0.3.0` snapshot from vetoing
  reliability and observability improvements that are backwards-compatible.
  Documented per-field normalization also excludes the legacy health check's
  unconditional `status=ok`; Rust-native tests own the fail-closed health
  contract when durable state is unavailable. Tool and resource prose is now
  Rust-owned; compatibility checks retain supported inventory and input types,
  reject new mandatory inputs, and allow optionalization or clearer wording.

- **`send_message.auto_contact_if_blocked` now accepts explicit JSON `null`** (GH#255 Python parity, final delta): fastmcp 0.7.1 publishes nullable `["boolean", "null"]` schemas for `Option<T>` tool parameters and treats explicit `null` as omitted at extraction, so `null` and omission both take the server-default path (`messaging_auto_handshake_on_block`). The same widening applies to every optional tool parameter this server exposes. Dependency: fastmcp family 0.7.0 → 0.7.1; the pinned dispatch contract test flipped from asserting a loud typed rejection to asserting Python-parity acceptance.

- **`Dockerfile.release` is the new path for published images.** It packages
  the exact binaries that ship in the GitHub release — the ones `dsr`
  cross-builds — into the same runtime stage, so the container and the release
  tarballs are the same bytes, and a genuine amd64 + arm64 index takes minutes
  instead of an hours-long QEMU compile. It self-verifies: both binaries are
  executed inside the image (a wrong-architecture copy fails the build rather
  than shipping a container that dies on first start) and `am --version` must
  match the packaged version. `Dockerfile` remains the build-from-source path
  for building an image from an arbitrary commit.

- Dependency refresh: 48 crates advanced within their existing semver ranges
  (predominantly the `gix` family behind `vergen-gix`, which is build-time
  only). The runtime remains on the `asupersync = 0.4.9` / `sqlmodel = 0.4.0`
  universe, with FrankenSQLite advanced from 0.3.8 to the exact 0.3.11 release.


## [v0.3.30](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.30) — 2026-08-23 **[Release]**

Fleet-wide reliability campaign: root-caused the "97% error rate" display
and the progressive sluggishness that returned within a day of
`am clear-and-reset-everything`, plus a registry-clean dependency universe.

### Added

- **Transcript-safe identity creation (GH#255).**
  `create_agent_identity` now accepts `return_registration_token`
  (default `true`, Python-parity with the Python server's issue #154).
  When `false`, the freshly-minted registration token is omitted from
  the tool result and the response carries
  `registration_token_returned: false` instead; the token is still
  generated and persisted server-side. Unlike the Python server there is
  no per-session identity binding, so an opted-out caller sends with
  `verified_sender: false` unless it obtains the token via an
  operator/admin path — the tool description documents this.
  Also pinned by test: `send_message` with `auto_contact_if_blocked`
  omitted takes the server-default path (Python-parity), while an
  explicit JSON `null` is rejected loudly with a typed `InvalidParams`
  error naming the field (nullable `Option<T>` schemas are a pending
  fastmcp enhancement; the test flips to asserting acceptance once that
  lands).

### Fixed

- **Dashboard "Error %" no longer lies on idle servers.** HTTP request
  counters previously excluded every high-volume success path
  (`/healthz`, `/mail/ws-state`, web-dashboard polls) while still
  counting 401/404/405s, so a mostly-idle server displayed error rates
  approaching 100% (the infamous "97%"). All completed requests now
  count; the summary tile reports server faults (5xx) with 4xx shown
  separately, and the same math is used on every TUI surface.
- **`inbox_stats` recompute is no longer O(recipients × messages) inside
  every write transaction.** The uncorrelated `IN (SELECT … FROM
  messages)` subqueries (which FrankenSQLite does not rewrite into
  semi-joins) became indexed PK joins; `rebuild_all_inbox_stats` is one
  set-based `GROUP BY` aggregate. This was the main "everything slows
  down as the mailbox grows" driver.
- **Integrity guard stopped re-verifying the whole backup and walking the
  entire archive every 5 minutes.** Fresh `.bak` files skip
  re-verification (they are fully validated at creation); the archive
  drift reconcile (quick_check + read/JSON-parse of every message file)
  only retries when a prior drift was actually recorded.
- **`am robot` commands no longer read and parse every archive message
  file on every invocation.** The archive-lag probe uses a cheap file
  count and short-circuits when the local DB is populated and up to
  date — the source of multi-second CLI latency that regrew after resets.
- **A benign "project not found for current directory" no longer
  escalates into a 5.8-second corruption-flavored recovery diagnostic**
  (duplicate `lsof`/`ps` ownership scans, git forensic timeline, full
  verdict). Unregistered directories get a fast, honest info alert;
  genuine DB failures keep the recovery path, now on
  `VerdictOptions::fast()` with the duplicated ownership scan removed.
- **`GET /mail/ws-state?system_health=1` no longer runs an unbounded
  libgit2 ref sweep inline per request** on the 4-worker HTTP runtime
  (the cause of ws-state hangs while `/health` stayed responsive). The
  sweep and its config/dismissal loads are cached per configured
  interval.
- **ATC operator loop can no longer spin at ~1 kHz** when an agent review
  is overdue: waits clamp to the 250 ms tick floor and the sleep is
  computed from a fresh timestamp.
- **Dispatch zombies no longer 503 an idle server forever.** Timed-out
  blocking work that ignores cancellation still counts against admission
  for a bounded window (`AM_DISPATCH_ZOMBIE_ADMISSION_TTL_SECS`, default
  300s) and is then excluded, tracked, and metered
  (`zombies_expired`/`zombies_expired_total`), with both figures named in
  timeout diagnostics.
- **Tool metrics distinguish client refusals from server faults.**
  Invalid-input, not-found, policy/contact, feature-disabled,
  idempotency, cursor-window, and sender-token refusals now increment a
  new per-tool `rejections` counter (surfaced via
  `resource://tooling/metrics`); `errors` counts only server faults, so
  a healthy server with `WORKTREES_ENABLED=false` no longer shows
  `acquire_build_slot` at 100% error. Backpressure sheds record the call
  and a rejection instead of registering nothing.
- **Runtime SQLite `busy_timeout` dropped 60s → 20s**
  (`DB_RUNTIME_BUSY_TIMEOUT_MS`, compile-time-asserted below the 30s
  dispatch deadline) so lock-contended queries yield their thread before
  the dispatch layer zombifies it; one-shot recovery/maintenance paths
  keep 60s deliberately.
- **`column_exists` probes are DQS-safe on fsqlite 0.3.8+** (share
  scrub/scope): an unresolved double-quoted identifier degrades to a
  string literal, so the old `SELECT "col" … LIMIT 0` probe reported
  phantom columns; `PRAGMA table_info` now runs first.
- **Lock-free archive commits adapt to git2 0.21** and heal an
  unloadable HEAD before taking the reference-transaction lock
  (previously GIT_ELOCKED made in-lock healing impossible); a non-UTF8
  symbolic HEAD target now surfaces as an error instead of silently
  detaching via the `HEAD` fallback.

### Changed

- **Pool auto-sizing respects FrankenSQLite's concurrency contract.**
  `auto_pool_size()` now caps at 32 connections (was up to 200;
  min 4–16) — ≥10 concurrent autocommit writers is unsupported upstream
  (fsqlite bd-9inpb, P0) and the swarm-tested bound is N≤32. Explicit
  `DATABASE_POOL_SIZE` overrides are honored unchanged.
- **Dependencies resolve from crates.io** — asupersync `=0.4.9`, fsqlite
  `0.3.8`, sqlmodel `=0.4.0`, fastmcp `0.7.0`, ftui `0.5.0`,
  franken-agent-detection `0.1.10`, tru `0.2.3`. The machine-specific
  `/data/projects/frankensqlite`, `../sqlmodel-rel-0327`,
  `../frankentui`, `../toon_rust`, and `../franken_agent_detection`
  patches are gone (they made source builds fail on any host without
  those exact checkouts). Remaining path patches: `beads_rust`
  (registry pins asupersync `=0.4.4`) and `frankensearch` (registry
  0.3.2 predates the asupersync 0.4 universe).

## [v0.3.29](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.29) — 2026-08-19 **[Release]**

Post-0.3.28 hardening of the registry-engine adoption. The v0.3.28
binaries were cut from a snapshot that predates everything below.

### Fixed

- **`am archive restore` accepts archives containing cross-project
  messages
  ([#251](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/251)).**
  The recovery-receipt ownership joins required a message's sender (and
  a recipient) to belong to the message's own project, so a snapshot
  containing the welcome message that `macros contact-handshake
  --to-project` files under the *recipient's* project could never be
  promoted — every restore of a mailbox with any cross-project
  coordination failed with "recovery receipt message ownership join
  failed" and rolled back. Sender/recipient rows now resolve by agent id
  alone (genuinely missing rows still refuse promotion, and the refusal
  message says which class it found), the mislabeled
  `OrphanMessageSender` schema invariant matches, and a regression test
  pins the handshake shape restoring while true orphans keep failing
  closed.

- **Recovery no longer leaves FrankenSQLite WAL-cert sidecars beside a
  replaced database — ends the non-converging "Page N: never used"
  heal loop
  ([frankensqlite#364](https://github.com/Dicklesworthstone/frankensqlite/issues/364)).**
  The engine's `-wal-cert` / `-wal-cert-head` sidecars carry frame and
  `db_size` state for the specific database file they were written
  beside. Repair/reconstruct promotion rotated only `-journal` / `-wal`
  / `-shm`, so a stale cert survived the file swap and the engine's
  next open replayed it, re-extending the fresh database to the old
  file's exact page count and orphaning the entire gap within seconds
  — which made every heal self-defeating. The cert suffixes now rotate
  with the classic sidecars through every recovery path
  (candidate-conflict checks, live-sidecar probes, post-checkpoint
  quarantine, promotion quarantine, rollback restores), with a
  promotion regression test and doctor-receipt labels for the new
  sidecar kinds. An engine-side ask (bind the cert to the db file's
  identity) is filed upstream as frankensqlite#364.
- **A misspelled or phantom `project_key` answers quickly with the
  "did you mean" message instead of an 11-second stall that the CLI
  reported as a raw `os error 11`.** Two paired defects: (1) every
  project-lookup miss ran the orphaned-project inventory augmentation —
  four anti-join scans over `messages`/`agents`/`file_reservations`/
  `product_project_links` plus per-orphan MIN() aggregates, twice
  (lookup fallback, then fuzzy suggestions) — even though those
  placeholder rows can only ever match the literal
  `[unknown-project-N]` shape; the scans are now gated on that shape
  and the suggestion pass reads plain project rows only. (2) The CLI's
  daemon-proxy tool-call deadline was 10s — just under that server-side
  worst case — and a deadline expiry surfaced the raw transient errno
  (`Resource temporarily unavailable (os error 11)`) instead of a
  timeout message. The deadline is now 30s (matching the local-fallback
  bound) and an exhausted response/send deadline reports a legible
  `request to … timed out after …` error with unchanged
  unavailable-classification semantics.
- **`am doctor mcp-selftest` runs a valid MCP lifecycle
  ([#248](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/248)).**
  The self-test now sends the standard `notifications/initialized`
  notification and a `tools/list` with an explicit empty params object,
  so release qualification exercises the lifecycle real clients use.
  The released v0.3.28 `am` still reports the self-test false negative;
  the fix is diagnostic-only.
- **Auto-handshake no longer converts transient store contention into a
  spurious "Contact approval required" refusal.** `send_message` /
  `reply_message` checked the handshake result with `.is_ok()` alone;
  a busy/recovery/validation blip during the handshake's own writes now
  gets one classified retry, while policy refusals keep their exact
  semantics.
- **fsqlite 0.3.4 contention absorbed with bounded retries** in three
  spots the pre-registry engine never stressed: the pre-transaction
  message-id floor read, pool checkout (BusyRecovery / validation-ping
  failures, 6 attempts with backoff), and inbox reads. Under saturated
  hosts these previously surfaced raw `ResourceBusy` / "connection
  validation failed" errors to tool callers.

### Changed

- **The full test gate is now green on saturated gate hosts: load-lab and
  latency-measurement suites run exclusively, and era-stale latency budgets
  were recalibrated to measured same-host reality.** Three structural fixes:
  (1) the `v3_lexical_*` Tantivy search tests each get a private per-process
  index directory — the old fixed `$TMPDIR` path was guarded by an in-process
  mutex that nextest's process-per-test model cannot see, so concurrent test
  processes raced on the Tantivy writer lock; (2) stress/load/SLO suites
  (`stress_pipeline*`, `load_bench`, `load_concurrency`, `db::stress`, the
  CLI transport-harness gates, PTY/TUI perf tests) are scheduled by nextest
  with `threads-required = "num-test-threads"`, so latency assertions measure
  the code on an effectively idle machine instead of measuring the host
  scheduler under 128-way oversubscription; (3) three hard budgets that were
  calibrated on 2026-02 hardware with the pre-registry engine — the 30-agent
  pipeline p99 (10s → 120s), and the swarm lab's max-operation p95/p99
  (1s/3s → 4s/6s) — were recalibrated to ~2x the measured idle numbers from
  the same-host v0.3.27-vs-main A/B (see benches/BUDGETS.md "Era note
  (2026-08-18)", which records why these were environment-era artifacts and
  not engine regressions).

- **fastmcp resolves from the dedicated gated clone
  `../fastmcp-rel-0328`** (pin history: 206d583 → 2a5ee3b, the fastmcp
  GH#250 rev: unknown legacy methods are `-32601` Method Not Found and
  streamable HTTP survives malformed POST bodies), and the sqlmodel
  patch uses the relative `../sqlmodel-rel-0327` path so dsr buildroots
  resolve it on every host.
- **Gate suites realigned with shipped architecture** (fsqlite 0.3.4 /
  era-aware fastmcp): ATC tests seed and verify through the atc.sqlite3
  sidecar, reconstruct fixtures are identity-strict (br-r6awv
  semantics), export-FTS tests read back through canonical SQLite, MCP
  protocol tests speak the gated lifecycle, and stale CLI/TUI goldens
  were regenerated. Three upstream fsqlite 0.3.4 bugs found during
  gating are filed in the FrankenSQLite tracker (bd-q3hu3, bd-qgh42,
  bd-dhhxp).

### Known issue — stress-suite latency budgets don't hold on current gate hardware (NOT an engine regression)

Settled by a same-host A/B: the v0.3.27 tree (pre-registry engine,
built from the preserved 0.3.27 release buildroot) and current main,
run back-to-back on the same idle 64-core host, both deliver the
30-agent DB+Git pipeline fully correct (150/150, 0 errors) at
statistically identical latency — v0.3.27 p99 = 39.8s, main p99 =
38–47s — against the suite's 10s budget and its checked-in 6.8s
baseline from different-era hardware. The fsqlite 0.3.4 adoption is
NOT the cause (the initially-filed engine bug was retracted and closed
as bd-pr6ii after this measurement); the budgets and baselines are
stale for this host class. The same applies to the three sibling
suites that exceed their 240s watchdogs
(`stress_multi_project_120_agents`, `swarm_load_lab_ci_smoke`,
known-bad-git `scenario_a_clean_baseline`). These four stay red until
the budgets are recalibrated against measured per-host baselines —
deliberately unmasked so the recalibration happens consciously. The
directly-observed fsqlite 0.3.4 error-shape bugs (bd-dhhxp, bd-q3hu3,
bd-qgh42) are independent of this and remain open upstream; the CLI
bench catalog also needs care — `mail_threads` references a removed
verb and the criterion archive bench trips the ephemeral-project guard
(needs `AM_ALLOW_EPHEMERAL_PROJECT_ROOTS=1`).

---

## [v0.3.28](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.28) — 2026-08-16 **[Release]**

Rollup of everything since v0.3.27: the #246 standby-resident takeover
(fleet-critical fix for the restart-loop class), the #247 integrity split,
the #244 reservation-parity fix, the #245 pool-timeout stall fixes, and the
#243 installer service-management fail-safe.

### Fixed

- **Managed duplicates stand by instead of restart-looping forever (#246).**
  When `agent-mail.service` found a verified Agent Mail peer already owning
  the storage root (an interactive `am`, or an orphan outside the unit), it
  logged "managed duplicate exits successfully" and exited 0 — which can
  never converge: `Restart=always` units relaunch any exit unconditionally
  (NRestarts=165 observed in the field), and the shipped `Type=notify` unit
  counts an exit before `READY=1` as a protocol failure, so even
  `Restart=on-failure` looped. The managed duplicate now stays resident: it
  notifies `READY=1` plus a descriptive `STATUS=standby: …`, supervises the
  peer's MCP endpoint, and retries the full startup coordination once three
  consecutive probes confirm the peer stopped serving. The unit reports
  `active` with a flat restart counter while an outside owner serves, and
  automatically reclaims the port the moment that owner exits. No unit-file
  change is required; both the shipped `Restart=on-failure` template and
  older `Restart=always` units converge. Follow-up in the same release: a
  managed flock loser that finds an alive-but-not-yet-serving
  restart-coordination holder (`ContendedAliveHolder` — e.g. two managed
  standbys re-coordinating after their incumbent dies, while the winner is
  still in reconstruct/salvage) now enters the same resident standby loop
  instead of erroring out; the erroring path burned one `StartLimitBurst=5`
  slot per `RestartSec=30` and permanently failed the loser unit in 150s
  whenever the winner's boot exceeded ~2.5 minutes. Unmanaged (human-run)
  invocations keep the fail-closed refusal.
- **`am doctor triage` can no longer report `ok / 0 findings` on a database
  stock SQLite calls malformed (#247).** Three compounding defects fixed in
  the shared integrity surfaces (used by the doctor probes, the background
  integrity guard's canonical acceptance path, and recovery promotion):
  (1) drivers that return the whole `integrity_check` output as one
  newline-joined value are now split into one detail per reported line, so a
  single "row" can no longer hide arbitrary page loss (or smuggle real
  corruption lines past a benign substring match); (2) the benign
  "`Page N: never used`" freelist-slack class is now bounded
  (`BENIGN_UNUSED_PAGE_ROW_LIMIT` = 16 rows) — mass page loss (59–72% of all
  pages in the field reports) is treated as corruption, and the REINDEX-only
  fast path is likewise disqualified; (3) every full check now passes an
  explicit `integrity_check(1000000)` limit instead of the bare pragma's
  silent 100-error cap, with bare-form fallbacks for engines that reject the
  argument. Corruption verdict strings are summarized (distinctive rows
  preserved, repetitive unused-page rows elided with explicit counts) so
  uncapped output cannot flood journals.

- **`reservation_parity` no longer fails health forever on released rows with
  no archive artifact (#244).** A *released* DB reservation missing its
  current-generation archive artifact is now informational
  (`released_missing_archive`), not drift: it is not a lock hazard (br-74sxo —
  "a missing artifact needs no heal"), the retention prune deletes the row in
  due course, and after reconstruct-from-archive the artifact typically still
  exists under the prior generation's stamp. Previously these counted as
  `missing_archive` hard drift with no fixer, so `am doctor health` returned
  rc=1 permanently on a healthy mailbox (the mirror of #173/br-5xbua). An
  *active* row missing its artifact remains drift and still self-heals via
  reconcile-on-read. Health-line examples now list drift examples before
  informational ones, so `fields=[missing_archive=…]` is no longer illustrated
  by unrelated `foreign_generation_artifact` entries.
- **Pool acquire timeout lowered below the MCP request deadline (10s vs 30s,
  #245).** `DEFAULT_POOL_TIMEOUT_MS` equaled the 30s dispatch deadline, so a
  stalled connection acquire and the outer request deadline expired in the
  same instant and every DB stall was reported as
  `stage=blocking_dispatch_unattributed` — the pool's specific "acquire
  timeout" error could never surface. The timeout bounds only the wait for a
  connection (create/init, including migrations and archive reconstruction,
  is not cut off), and a regression test now pins the ≥2x margin against
  `ECOSYSTEM_CLIENT_DEADLINE_MS`. A compile-time assert keeps the two
  constants from ever re-aliasing.
- **Timeout diagnostics report *current* health, name the queue honestly, and
  expose pure git latency (#245).** The p99 evidence attached to a dispatch
  timeout now comes from a trailing 10-minute two-epoch window
  (`p99_window_secs=600`) instead of process-lifetime histograms — one
  historical 25s stall can no longer pin the displayed p99 for a 2d8h
  process. `archive_commit_p99` is renamed `archive_commit_queue_p99` (it is
  enqueue-to-durable queue latency, not git work), `git_commit_p99` is
  exposed beside it, and both archive stages are annotated off-request-path
  since ack-fast.
- **One-time DB initialization can no longer park every tool call forever
  (#245 stall hunt).** The pool's per-database init gate previously made
  every non-initializing caller await it with no deadline: a wedged or slow
  initialization (archive reconcile behind the storage publication fence, a
  slow migration, a filesystem stall) parked every DB-needing dispatch
  thread in `futex_do_wait` while the process looked idle. Waiters are now
  bounded by the pool acquire budget (10s) and fail with an attributed,
  retryable "initialization in progress" error; only the initializer runs
  unboundedly, and an unwinding initializer resets the gate for retry.
- **`register_agent` without a name can no longer overwrite an existing
  agent (#213).** An auto-generated name that collided with an
  already-registered agent used to fall into the explicit-name upsert and
  silently replace that agent's `program`/`task_description` while acking a
  "fresh" registration. Auto-named registration now claims its name with a
  strict transactional insert-if-absent, redrawing on collision (bounded at
  16 draws) and returning a retryable `CONFLICT` on exhaustion. Explicit
  re-registration keeps its documented upsert semantics.
- **Windows extended-length (`\\?\`) storage roots: archive write-back works
  (#216).** Relative-path computation mixed plain and verbatim spellings
  (bases were normalized, canonicalized targets were not), so every archive
  artifact write failed on `\\?\` roots — 507 consecutive failures on a
  fresh DB armed the durability latch and refused the first `send_message`.
  A spelling-tolerant comparison layer (`relative_to_normalized` /
  `path_starts_with_normalized`) now backs `rel_path_cached`, the
  missing-target fallback, and attachment containment checks; plain-path
  behavior is byte-for-byte unchanged.
- **`install.sh --dest` no longer rewrites the live `agent-mail.service`
  (#243).** Service management (unit rewrite, enable, restart, legacy
  Python-unit stop, macOS LaunchAgent repair) is skipped entirely when
  `--dest` points outside the default install locations, and a new
  `--no-service` flag forces the same skip anywhere — a scratch/CI
  verification install can no longer point a production unit's ExecStart at
  a deletable directory. The service-management step now announces exactly
  which unit it is about to install/enable/restart (and which plist it is
  about to rewrite) before touching it, and
  `tests/e2e/test_install_no_service.sh` pins the gate with a fake-systemctl
  capture harness (zero systemctl invocations under a scratch `--dest` or
  `--no-service`; default-location installs still manage the service).
- **Graceful shutdown can no longer park forever (long-uptime "my TUI died"
  class).** The shutdown control message was a silent-drop `try_send` onto a
  bounded channel, and the main thread then waited on the HTTP supervisor
  with an untimed `recv()` — a wedged supervisor left the process parked
  forever with the TTY already restored. Shutdown delivery now retries
  bounded, the supervisor wait uses 15s escalation slices with a 60s budget,
  and the TUI DB-poller join is bounded (5s) with a detach fallback. The
  pure-headless park remains unbounded by design (it is the serving state).
- **A poisoned archive-backlog head op no longer wedges the backlog
  forever.** Backlog head operations are capped at 8 attempts, then
  dead-lettered to `<storage_root>/doctor/backlog_dead_letter.jsonl` (10MiB
  cap) with the durable journal quarantined under
  `.archive_backlog/failed/` (moved, never deleted) so the queue advances
  instead of retrying a permanently-failing op every 5s for days while the
  backlog fills and later writes drop.

### Added — long-uptime crash forensics

- **Every panic now leaves a structured crash marker on disk.** A
  process-wide panic hook appends message, location, thread, backtrace,
  version, and uptime to `<storage_root>/doctor/crash_markers.jsonl` (5MB
  cap) before the default stderr printer runs — a weeks-old crash in a
  closed tmux pane is no longer unattributable.
- **A TUI panic no longer kills the MCP server ungracefully.** The TUI main
  thread is wrapped in `catch_unwind`: a panic in update/render converts to
  an error routed through the normal graceful-shutdown sequence (WBQ flush,
  worker shutdown) instead of unwinding past all of it mid-frame.
- **Write-queue mutexes recover from poisoning.** A panic on any thread
  holding the deferred-write/replay-compensation mutexes previously
  cascaded panics into every other thread that touched them; they now
  recover the guard (`PoisonError::into_inner`) and degrade to
  slightly-stale bookkeeping instead.

### Changed — dependency graph

- **asupersync 0.4.4 → 0.4.5 and FrankenSQLite 0.3.2 → 0.3.4, both resolved
  from crates.io.** The `/dp/asupersync` and `/dp/frankensqlite` path
  patches are gone; asupersync 0.4.5 carries the timer-parked-task
  cancellation wakeup fix (#61). The sqlmodel family still awaits a 0.4.x
  crates.io lockstep release and is patched to a dedicated stable clone
  rather than the moving sibling checkout.

## v0.3.27 — 2026-08-14 **[Release]**

Fast-follow to v0.3.26 (next day): the silent read-only attach that made
upgraded `am` installs look broken is now an explicit choice, the whole
dependency graph moves to the latest asupersync (0.4.4) and FrankenSQLite
(v0.3.1 lineage), and the archive-read path drops its biggest per-read cost.

### Fixed — the "my TUI is gone" report

- **Plain `am` under a live server asks instead of silently degrading
  (br-mljnz).** On a terminal: `[Enter/a]` attach read-only (safe default),
  `[t]` full takeover, `[q]` quit; automation keeps the silent attach;
  `AM_ATTACH_MODE=attach|takeover|ask` presets the answer.
- **`--takeover` (and `[t]`) stops a conflicting managed service through its
  supervisor** (`systemctl --user stop` / `launchctl bootout`) so systemd
  cannot restart-fight the interactive session, and restarts it when the
  session ends. Previously takeover seized the mailbox and then fought the
  supervisor's restart loop.

### Changed — engine and runtime

- **asupersync 0.4.3 → 0.4.4** across the sibling graph (am, sqlmodel,
  beads_rust, fastmcp). Audited: no `JoinHandle::abort`/`JoinSet` usage
  anywhere, so 0.4.4's abort-vs-acknowledged-cancel change has zero exposure.
- **FrankenSQLite engine advanced to the v0.3.1 lineage** (branch
  `release-engine-0327`, commit `705ea842b`): the append-gate freelist fix
  (single-writer DDL batches no longer refused with phantom snapshot
  conflicts — the bug that blocked adopting the crates.io 0.3.1 tarball),
  the waiter-livelock fix, CONCURRENT EOF abandonment-pool fixes, and JSONB
  encoding corrections. Registry fsqlite adoption still waits for a 0.3.2
  that contains the append-gate fix.
- **Canonical evidence reads no longer consume the source family's sidecars.**
  With no checkpoint-on-drop, a hot `-wal` is the engine's normal resting
  state; receipt snapshots and the full-integrity gate now run against a
  settled private staging copy, so restores keep their quarantine evidence
  and the receipt witnesses untouched bytes.

### Fixed — v0.3.26 issue-sweep remainders

- Archive reads no longer walk the entire archive working tree (#235):
  persisted per-repo mutation epoch replaces two full `git status` walks per
  post-write read, with automatic fallback for archives written by older
  binaries.
- The periodic integrity guard no longer fail-opens on canonical
  disagreement (#214): `reconcile_with_canonical` accepts the canonical
  verdict only for the known COLLATE NOCASE class.
- The integrity guard cross-counts index vs table rows on the full-check
  cadence (#214), so index/table desync is caught at runtime instead of
  only by the CI tripwire.
- `health_check` surfaces retention/reclaim state (#210) from the same
  single inventory behind `am doctor health`; `*.stale*` artifacts gained a
  retention matcher.
- The fail-closed send profile has no token-free paths left (#237):
  `macro_contact_handshake` forwards `sender_token`; `reply_message` returns
  the same redacted receipt as `send_message` under the profile.
- `am doctor triage` distinguishes "no report yet" from "clean" (#214).

### Known

- `durability_probe_rejects_pooled_only_retained_autocommit_agent` stays
  `#[ignore]`d pending frankensqlite bd-wd904 (retained-autocommit rows
  visible to fresh connections). Production pool connections run
  `autocommit_retain=OFF`; the guarded shape cannot arise outside the
  harness.

---

---

## v0.3.26 — 2026-08-13 **[Release]**

Recovery-convergence and field-report release. v0.3.24 (the last published
build) is ~290 commits stale and is the version implicated in most open field
reports; this release ships every fix landed since, plus a sweep that closed
or advanced all sixteen open GitHub issues. Upgrading is strongly recommended:
one production mailbox crash-looped through **75,347 systemd restarts** on a
failure mode this release removes.

### Fixed — recovery must always converge

- **Reconstruct can no longer destroy real messages on canonical-id
  collisions ([#213](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/213) family, br-r6awv).**
  Cross-project (and same-project generation-reuse) collision losers were
  inserted mid-walk under `max(rowid)+1`, which could occupy a *later* archive
  file's canonical id; that real file was then silently dropped as a
  "duplicate". Collision losers now insert in a second pass after every
  canonical id is settled; duplicate detection compares identity
  (`created_ts` + subject), never numeric id alone; the canonical insert is a
  plain `INSERT` (loud, not destructive); salvage recognizes content the
  candidate already carries under a different id and maps instead of
  re-inserting.
- **A duplicate-polluted or id-reused source can no longer wedge promotion
  forever.** The promotion guard treats reduced multiplicity of a surviving
  identity as deduplication, not loss (only fully absent identities refuse
  promotion), and canonical files without parseable timestamps get a
  deterministic `created_ts` from the filename stamp instead of a fresh
  `now_micros()` per parse — which had bred new junk rows on every rebuild.
- **Every integrity surface stops under-reporting
  ([#214](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/214)).**
  The canonical-disagreement fail-open is narrowed to the known COLLATE NOCASE
  false-positive class; anything else keeps the primary probe's verdict. The
  GH#213 CI tripwire now actually probes (NOT INDEXED table scans, forced
  index plans, `sqlite_master`-enumerated indexes) instead of reading one
  btree five ways. `health_check` retains failed full-integrity evidence.
- **Archive maintenance self-heals stale locks
  ([#233](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/233),
  [#234](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/234)).**
  A `maintenance.lock` left by a killed pre-0.3.25 run is quarantined (rename,
  never delete) once provably unowned and stale; the reap is TOCTOU-hardened
  with dev/ino fingerprints; evidence records move out of `.git/objects/` and
  are pruned move-only; an evidence-write failure under disk pressure no
  longer aborts the one job that reclaims space; a fresh repo's first cycle
  no longer fails on zero packfiles.

### Fixed — security

- **Loopback RBAC no longer fail-opens behind reverse proxies
  ([#231](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/231)).**
  The unauthenticated loopback writer grant (which fixed the fresh-install
  403s) now additionally requires no forwarded headers and a loopback peer
  address, so a proxied deployment cannot hand writer roles to remote
  callers. RBAC denials are diagnosable: the 403 names the applied role, the
  denied tool, and the remediation, and emits an `http_rbac_denied` warning.
- **`reply_message` honors the fail-closed send profile
  ([#237](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/237)).**
  Reply was a token-free path to speak as any registered agent while the
  profile was on; it now routes through the same sender verification as
  `send_message`, before any write.
- **The pre-commit guard fails closed on archive-resolution errors
  ([#228](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/228)).**
  Permission/IO errors during archive resolution were coerced into
  "no project matches → allow"; a chmod-000 storage root could bypass an
  active exclusive reservation. Resolution errors now route through
  `fail_closed` (honoring `AGENT_MAIL_GUARD_MODE=warn` and advertising
  `AGENT_MAIL_BYPASS=1`).

### Fixed — field reports

- **macOS: `am mail search` and share/export work with `/var`-rooted TMPDIRs
  ([#230](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/230)).**
  One strict firmlink predicate in core now backs every symlink guard,
  including all six share-crate export/deploy paths.
- **Windows: extended-length (`\\?\`) storage roots
  ([#216](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/216)).**
  Project identity (`human_key` and slug) no longer persists the verbatim
  spelling, with upgrade-in-place matching for rows written by older builds.
- **`am inbox` no longer consumes messages it never displays
  ([#229](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/229)):**
  robot inbox listings pass `mark_read: false`; the unread-only default is
  documented.
- **`resource://file_reservations` reads through a query-only pool
  ([#241](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/241))**
  and no longer fails with "attempt to write a readonly database".
- **Idle mailboxes stop logging `no such table: atc_experiences` every
  ~6 minutes ([#232](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/232)):**
  ATC ticks gate on sidecar schema presence and never create a 0-byte
  sidecar as a side effect.
- **Inbox-event cursors bootstrap correctly
  ([#238](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/238)):**
  a monitor positioned on an empty inbox no longer gets `CURSOR_EXPIRED`
  when unrelated recipients advance the global sequence; expiry requires
  actual pruning evidence.
- **`am legacy import` preserves the source database
  ([#236](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/236)):**
  copy-only import, `immutable=1` source opens (WAL-safe via staging copy),
  failure receipts with staged partial targets so retries are unblocked, and
  an already-satisfied v20 migration is detected without triggering the
  engine schema reload.
- **Backup rotation stages instead of deleting
  ([#210](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/210)):**
  evictions move to `doctor/reclaimable/rotation-<ts>/`;
  `AM_BACKUP_ROTATION_DELETE=1` restores the old behavior; recovery
  retention is byte-budgeted per category.

### Added

- **`get_message_delivery_receipt` (tool count 39 → 40,
  [#218](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/218)):**
  message-ID-bound delivery facts — persisted, signaled (via the durable
  signal-receipt ledger), and acknowledged per recipient — now registered and
  reachable.
- **`am agents resolve-pane`
  ([#240](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/240)):**
  read-only pane-identity resolution with identity source categories.
- **`idempotency_key` on `send_message` / `reply_message` /
  `acknowledge_message`:** exact retries after timeouts replay the original
  grant instead of duplicating.
- **`am inbox-events` / `fetch_inbox_events`:** durable, restart-safe
  per-recipient delivery cursors ([#238](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/238)).

### Engine

Release binaries are built against a frozen FrankenSQLite engine (v0.3.0
lineage, branch `release-engine-0326`, commit `dabbccea6`) carrying two
verified fixes over the 0.3.0 tag: the verbatim-CREATE comment capture that
made every am-initialized database unreadable by stock `sqlite3`
("malformed database schema", bd-lgolw), and the detached drop-time WAL
checkpoint that rewrote the database family ~50ms after an async
connection's `drop()` returned, underneath forensic/salvage readers
(bd-daqmp). Every platform binary was probe-verified (`am migrate` + stock
`sqlite3` schema read) before packaging; the query-only and salvage
byte-neutrality keepers are 2/2 green at this engine.

---

## v0.3.25 — 2026-07-25 **[Tag only]**

Tagged but never published. Contains the GH#208 recovery-guard
identity/volatile split, the GH#229 robot-inbox `mark_read` fix, and the
GH#203/#204 follow-ups. All of it ships in v0.3.26.

---

## v0.3.24 — 2026-07-25 **[Release]**

Point release after v0.3.23; see the git history between the tags for the
full commit-level detail.

---

## [v0.3.23](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.23) — 2026-07-24 **[Release]**

Reliability release. v0.3.22 aborted the daemon on Linux at production scale
and made every DB read time out on macOS; both are fixed here. Upgrading is
strongly recommended for anyone on v0.3.22.

### Fixed

- **Worker threads no longer run on Rust's 2 MiB default stack ([#202](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/202)).**
  A stack overflow is not recoverable in Rust — the runtime aborts the process,
  it cannot be caught, and every other thread's in-flight work dies with it.
  `am-archive-read` ran the full archive reconstruction/salvage path on 2 MiB and
  aborted the daemon on a production-scale mailbox (~2.6k agents / ~18.3k
  messages), while the same code was fine driven from the main thread's 8 MiB
  rlimit stack.

  `am-archive-read` was not the only exposure: the operator dashboard's refresh
  worker reaches the same path via `ObservabilitySyncDb::archive_snapshot` on a
  1200 ms loop, so fixing only the reported thread would have left the daemon
  abortable. Sizing is now uniform rather than rationed to threads that look
  deep — a new `mcp_agent_mail_core::worker_stack` module holds one policy and
  all 30 `thread::Builder` chains carry an explicit stack size. Thread stacks are
  reserved address space committed lazily per page, so an untouched 32 MiB stack
  costs ~0 resident memory.

  Tunable via `MCP_AGENT_MAIL_WORKER_STACK_MB` (clamped 8..512; the legacy
  `MCP_AGENT_MAIL_READ_SNAPSHOT_STACK_MB` is still honored). `RUST_MIN_STACK` is
  folded in explicitly, since `Builder::stack_size` would otherwise override it
  and silently lower operators who had already raised it as a workaround.

- **Archive-read snapshots no longer self-invalidate on macOS ([#203](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/203)).**
  `run_build` required both the exact (content) and cheap (metadata) generations
  to agree across its snapshot-decision probes — but the probes themselves open
  the live database, and a FrankenSQLite open bumps the file's mtime on
  macOS/APFS without changing a byte. The gate could never converge: every build
  returned `Busy`, `acquire_if_needed` re-claimed in a tight loop, and every
  DB-read tool call burned the full 30 s dispatch budget.

  Publication now gates on exact-generation stability alone. This does not weaken
  the [#198](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/198)
  contract: writes are bracketed by `WriteGuard`, which advances both
  `WRITER_EPOCH` and the slot invalidation epoch on entry *and* exit, and
  publication is fenced on those epochs — so a write that landed and reverted
  inside the probe window is still caught.

- **`reply_message` no longer reports live messages as missing ([#204](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/204)).**
  It was the only message surface gating on raw project-row equality, so a
  mailbox carrying forked identity rows resolved a message everywhere except
  there. Project identity is now compared via `resolve_project_path` —
  filesystem canonicalization, which collapses exactly the
  [#194](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/194)
  aliases and nothing else. Notably *not* slug comparison: `slugify` collapses
  every non-alphanumeric run to one dash, so `/srv/app-one` and `/srv/app_one`
  share a slug, and using it would have admitted replies across distinct
  projects.

  The rejection now states that the id exists but is out of scope, without
  naming the owning project — message ids are globally sequential, so echoing
  the owner's key would let any agent enumerate ids to map projects it cannot
  access.

### Changed

- ftui 0.5 `TerminalCapabilities`: true-colour detection moved onto the
  `ColorDepth` enum.
- Dependency refresh across ~184 packages; asupersync 0.3.9.
- `docs/OPERATOR_RUNBOOK.md` gains a **Worker Thread Stacks** section covering
  the sizing policy, the tunables, and the `RUST_MIN_STACK` interaction.

### Known issues

- The 120 s archive-read `BUILD_TIMEOUT` still exceeds the 30 s dispatch
  timeout, so a build legitimately taking 31–120 s will still time the caller
  out and invite a retry (noted in
  [#203](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/203)).
- FrankenSQLite remains on the published 0.1.18 rather than the newer sibling
  checkout: `main` there is mid-async-refactor and does not compile.

---

## [v0.3.22](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.22) — 2026-07-22 **[Release]**

### Recovery correctness and portable archives

- Archive reconstruction now preserves project identities, agent recovery
  fields, registration credentials, recipients, and migration continuity
  across repeated recovery generations. Recovery candidates are validated with
  canonical SQLite before promotion, and an unreadable prior generation plus
  its sidecars is preserved under a receipted quarantine instead of being
  mistaken for a disposable staging file (#186, #187, #191).
- Export snapshot destinations are written and their FTS5 indexes finalized
  with canonical SQLite on the disposable side of the pipeline. This prevents
  FrankenSQLite's persistent pathname namespace from following a renamed
  staging database, produces stock-SQLite-clean FTS5 artifacts, preserves
  `reaper_exempt` and `registration_token` for full-fidelity archives, and
  removes registration credentials from sharing presets.
- Clean committed archive inventories are cached by Git generation, eliminating
  repeated full-tree scans on archive-aware tool and resource reads while dirty
  generations continue to bypass the cache (#192).

### Runtime, identity, and operator safety

- Non-MCP HTTP paths now run through a bounded blocking-dispatch pool, so a
  `/mail` or 404 request cannot wedge the shared MCP listener. Startup WAL/SHM
  forensic snapshots also have bounded retention (#184, #185).
- Doctor adopts the live daemon's mailbox identity, diagnoses archive/DB parity
  against the database actually being served, and detects live macOS file and
  listener owners before authorizing mutation (#193, #195).
- Filesystem case aliases collapse to one project identity on case-insensitive
  filesystems, preventing split agents, orphaned reservations, and permanent
  archive parity drift (#194).
- ATC refreshes stream bounded population summaries instead of retaining an
  ever-growing anonymous heap in a long-running daemon (#190).
- A bounded, read-only `check_file_reservation_conflicts` tool now provides an
  authoritative pre-edit conflict check with exact/glob/ancestor semantics,
  fail-closed malformed-pattern handling, and no registration or cleanup side
  effects. The implementation was independently mined from PR #196.

### Installer and updater reliability

- The installer supports stock macOS Bash 3.2 under `set -u`, persists a
  complete installer copy for later managed uninstall after `curl | bash`, and
  leaves any existing saved copy untouched if that persistence fetch fails
  (#189).
- `am update` recognizes and safely unwraps the nested release archives emitted
  by older manual release tooling while retaining checksum and path-safety
  validation (#188).

### Migration robustness and build

- A statistics-only `ANALYZE` migration whose target table is absent no longer
  aborts `migrate_to_latest`. Previously, a database whose `atc_experiences`
  table was missing (e.g. after a corrupt-page loss while the create/alter
  migrations were already recorded applied) made `v16_analyze_atc_experiences`
  hard-fail with "no such table", which wedged the whole server into DB-degraded
  mode where every MCP write returned a generic "database error". The migration
  runner now treats a missing-table `ANALYZE` as vacuously satisfied — it records
  the migration and continues — since query-planner statistics change no schema
  and no data (GH#185).
- Build fix: `ConsoleCaps::from_capabilities` was updated for the current
  `frankentui` API, whose `TerminalCapabilities` replaced the boolean
  `true_color` field with a `color_depth: ColorDepth` enum.

---

## [v0.3.21](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.21) — 2026-07-10 **[Release]**

### Fixed: the TUI no longer degrades into a mostly blank screen

- The app-level Bayesian diff advisory no longer translates `Deferred` into an
  `EssentialOnly` frame. That path did not defer terminal output; it erased most
  of the model before FrankenTUI's real diff writer saw it.
- The advisory frame budget now matches the TUI's 100 ms fast cadence instead of
  retaining a stale 16.6 ms/60 fps threshold that classified healthy frames as
  late.
- The runtime load governor is pinned to full-fidelity rendering and the
  conformal degradation gate is disabled for this operator console, so load
  shedding cannot remove visible content.
- The full traversal E2E now reconstructs the terminal with `pyte` and measures
  visible cells. Pressure, resize, flash, and a 180-second/360-step soak therefore
  fail on an actually blank screen rather than relying on emitted ANSI byte
  counts. The release candidate recorded zero empty frames and zero low-visibility
  soak samples.
- FrankenTUI's native-only runtime now routes recoverable panic boundaries
  through its backend-neutral cleanup API, fixing production builds that do not
  enable the legacy crossterm backend. An isolated native-only CI feature gate
  prevents workspace feature unification from masking this again.

### Runtime, guard, and security hardening

- Added configurable predictive TUI tick scheduling while retaining the full
  rendering invariant above.
- Migrated the workspace to Asupersync 0.3.7.
- The pre-commit guard no longer depends on Python's private
  `fnmatch.translate` output shape and fails closed on invalid glob compilation,
  including Python 3.14 environments.
- Registration-proof nonces are stored durably in the database, so replay
  protection survives process restarts.

---

## [v0.3.14](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.14) — 2026-06-20 **[Release]**

### Fixed: real on-disk `storage.sqlite3` corruption under multi-agent swarm load (#152, #156)

The published v0.3.13 binary vendored a FrankenSQLite that predated two real
engine fixes, so a busy `serve-http` host coordinating a multi-pane swarm could
corrupt `storage.sqlite3` on disk (`2nd reference to page N` / `database disk
image is malformed`), tripping archive reconstruction and the durability latch
(agents experienced this as "agent mail crashed"). This release rebuilds against
the fixed FrankenSQLite:

- **frankensqlite #115** (`d1caefb5`) — concurrent-mode double-allocate of the
  same page → `2nd reference to page`.
- **frankensqlite #118** (`f28088b6`) — in-transaction `integrity_check` false
  positive that drove the downstream reconstruct loop.
- **FK/trigger INSERT placeholder canonicalization** (`ce846249`) — the
  `expected canonicalized numbered placeholder` error on reused pooled
  connections (surfaced as `request_contact` failures).

The git-backed archive runs ahead of the SQLite index throughout, so existing
data was always recoverable via `am doctor repair`; this release stops the
corruption at its source.

### `list_agents` bounded + reservation retention; reconcile defers under lock contention (#154, #151)

- **`list_agents` is now bounded** (default/clamped limit + optional
  `active_within_days` floor) and the slow active-reservation query was rewritten
  to a non-correlated anti-join — reservation queries no longer hit the 30s
  dispatch timeout (#154).
- **`file_reservations` retention sweep** hard-prunes released/expired rows past a
  configurable horizon (`FILE_RESERVATIONS_RETENTION_DAYS`, default 30); the git
  archive retains the full audit trail (#154).
- **Integrity reconcile defers under lock/busy contention** instead of escalating
  to a spurious archive reconstruction — stopping the reconstruct storm on a busy
  multi-writer mailbox (#151).

### Fixed: 32-byte WAL false positive (doctor FAIL + startup re-quarantine + reconstruct cascade)

Two real multi-agent-host incidents (ts1 + css, 2026-06-17) traced to the same
root cause: a healthy live `serve-http` leaves an **idle 32-byte WAL** (exactly
the SQLite WAL header, zero frames) between writes, and the size-only check
treated any `1..=32` byte WAL as "header-only/truncated".

- `am doctor health`/`check` **FALSE-FAILED** ("live mailbox needs repair: SQLite
  WAL sidecar is header-only/truncated (32 bytes)") on a database the live server
  opens and serves fine.
- The startup self-heal **re-quarantined the valid WAL on every restart**, and on
  one host the quarantine + a failed probe **cascaded into a full
  reconstruct-from-archive**; repeated recovery events left ~19 GB of `doctor/`
  diagnostic dumps.

**Root cause:** a complete 32-byte WAL header with a *valid magic* is a frameless
idle WAL the current engine opens **and checkpoints** without error (now pinned by
`engine_opens_and_checkpoints_a_32_byte_header_only_wal`). The historical
GH#99/#119 workaround that quarantined 32-byte WALs was guarding a *garbage*
(all-zeros, **invalid-magic**) 32-byte WAL — the size check conflated the two.

**Fix:** magic-aware classification. New
`wal_classify::wal_sidecar_is_truncation_artifact(path)` treats `0`-byte and
valid-magic-32-byte WALs as benign, and only `1..=31`-byte or invalid-magic
32-byte WALs as removable artifacts. All six WAL quarantine/refusal sites (the
pool startup self-heal, the five CLI startup/doctor sites including the
"needs repair" health gate, and the `wal_shm_sidecar_drift` detector) plus
`classify_wal_sidecar` now route through it. GH#99 is preserved — an invalid-magic
32-byte WAL is still quarantined.

### `am tui-dump` — non-interactive freeze escape hatch (br-bvq1x.9.6, I6)

- **New `am tui-dump` command (also `am robot tui-dump`).** When the interactive
  TUI looks frozen, agents previously had no safe read-out — and killing the
  process is forbidden. `am tui-dump --format json` returns the *same*
  situational snapshot the TUI renders: it fetches the live `/mail/ws-state`
  payload (with `system_health=1`, so the per-loop heartbeat liveness verdict is
  included and names the stalled loop) and falls back to a local SQLite
  situational read when the whole process is wedged or unreachable. It is
  read-only, classified so it **bypasses the mailbox-ownership refusal** (it must
  work precisely when a live server owns the mailbox), and **always exits 0** so
  an agent can always read state instead of resorting to a kill.
- **Heartbeat surfaces now point at the read-out first.** The I1/I2 TUI
  loop-liveness report (`am robot health`) carries a new `readout_command`
  field and, on a suspected freeze, directs agents to run `am tui-dump` *before*
  the headless restart (`mcp-agent-mail serve --no-tui`).

---

## [v0.3.13](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.13) — 2026-06-15 **[Release]**

Reliability batch focused on a real multi-agent-host incident: the ATC experience
ledger growing unbounded and wedging startup, plus TUI/service coexistence. All
changes are in the trusted-local, single-user model.

### ATC experience ledger can no longer bloat the DB or wedge startup

- **Hard-cap rotation for `atc_experiences` (br-78c6m).** A host accumulated a
  2.41 GB `atc_experiences` table (629K open/unresolved rows in 6 days) that
  pegged startup (full-ledger replay) so the server never bound its port. Root
  cause: the row-ceiling sweep only evicted *terminal* (resolved/censored/
  expired) rows, so an open/unresolved backlog was never bounded. The ceiling is
  now a true hard cap — it evicts terminal rows first (rollups preserved), then
  **force-rotates the oldest rows regardless of state** when an open backlog
  still exceeds the cap. The default ceiling drops 250 000 → **50 000** and the
  sweep cadence 1 h → **15 min**.

### TUI ↔ managed-service coexistence

- **Bare `am` coexists with the systemd/launchd service (br-2y10g).** Previously,
  launching the interactive TUI while a managed service was serving the same
  storage root dead-ended ("connect to it") because the restart-coordination lock
  made the take-over path unreachable. Bare `am` now stops the *managed* service
  for the interactive session and **restarts it on exit** (every exit path),
  giving true coexistence — the service is the always-on headless backend and the
  TUI is the occasional cockpit. (Stopping/restarting a managed service is
  reversible, unlike killing a foreground peer.)

### Startup, recovery & integrity reliability (`br-bvq1x`, `br-5mnkl`)

- **Bind the HTTP listener before unbounded DB recovery (`br-5mnkl`).** A
  degraded/oversized DB no longer blocks the listener bind; `/healthz` stays live
  within the bind deadline while the DB recovers in the background and `/health`
  reports `warming_up`/`unavailable` honestly.
- **Single-owner restart-coordination lock for `am serve-http` (D5).** Racing
  (re)starts for one storage root no longer kill each other's freshly-bound
  servers.
- **Commit coalescer self-heals a broken archive HEAD** instead of wedging
  forever; **doctor** detects a HEAD pointing at a missing/corrupt object.
- **Hard row ceiling groundwork for `atc_experiences` (br-bvq1x.11.6)** and
  **last-known-healthy verified snapshot + snapshot-preferred recovery (K2)**.
- **Canonical full-check fallback** stops the integrity guard false-flagging
  `COLLATE NOCASE` indexes.
- **Reconstruct preserves canonical message IDs** (verified + locked with a
  golden test, G5).

---

## [v0.3.12](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.12) — 2026-06-14 **[Release]**

Reliability-program (`br-bvq1x`) batch plus security-review hardening from [#149](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/149). All changes are in the trusted-local, single-user model; no behavior changes for the default loopback deployment.

### Security review hardening ([#149](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/149))

A thorough static security review (clean `cargo audit`; `#![forbid(unsafe_code)]` and fully-parameterized SQL confirmed) flagged a small set of self-contained, local-relevant hardening items. The prioritized ones are addressed:

- **CSRF guard on the web UI (review #1).** Mutating `/mail/` POST routes (overseer-send, mark-read, …) now reject any request lacking `Content-Type: application/json` or carrying a cross-site `Origin`/`Referer`. The trust check uses an *exact* CORS-allowlist match (`cors_explicitly_allows`), not the permissive `cors_allows`, so the guard holds even under the dev-default empty origin list. The web UI always sends `application/json` + a same-origin `Origin`, so only forged cross-site requests are blocked; non-browser API clients (no `Origin`) pass.
- **Baseline security response headers (review #10).** Every response — including auth-bypassed health routes and 401s — now carries `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer` (so a browser `?token=` query string cannot leak via the `Referer` header to CDN scripts), and `X-Frame-Options: DENY`. A strict CSP is intentionally left to a reverse proxy, since the web UI loads CDN scripts.
- **Non-loopback no-auth warning (review #2).** The server now logs a loud warning at startup when bound to a non-loopback host with no bearer token or JWT configured.
- **`SECURITY.md` + Private Vulnerability Reporting.** Added a security policy documenting the trusted-local threat model, the confidential reporting channel (GitHub PVR, now enabled), the security posture, and the hardening knobs (`HTTP_BEARER_TOKEN`, `APP_ENVIRONMENT=production`, rate limiting, reverse proxy) for deployments exposed beyond loopback.

The review's architectural items (self-asserted identity, client-chosen project keys, default-off auth/rate-limiting, permissive dev CORS) are by-design for the documented trusted-local model and are now explicitly documented as pre-exposure hardening steps rather than changed.

### Reliability program (`br-bvq1x`)

- **Corruption-specific circuit breaker (K3).** The DB layer distinguishes genuine corruption signatures from host-pressure-induced failures so the breaker no longer trips on transient overload.
- **Loss-honest salvage/recover reporting (K1).** `am doctor` reconstruct/salvage paths report what was and was not recovered instead of implying a clean rebuild.
- **Periodic SQLite maintenance (K4).** The off-hot-path integrity-guard worker now also runs passive WAL checkpoint + `ANALYZE` + `VACUUM` on independent cadences with a `journal_size_limit`, gated by `DB_MAINTENANCE_ENABLED` and per-op interval env vars.
- **Pool/FD backpressure metrics (K5).** `am robot metrics` gains a `resources` section surfacing configured pool limits, live pool/FD gauges, and repo-cache size, with actionable backpressure alerts.
- **Supervised-owner guard + `am doctor drain` (D4).** `am doctor repair`/`reconstruct` refuse (exit 3) when a live mailbox owner is present; `am doctor drain` reports `safe_to_mutate`. Startup self-heal passes `--allow-live-owner` internally, so boot behavior is unchanged.
- **Host-pressure section in `am robot health` (J1).** Surfaces disk/inode/load/memory pressure so "Database corruption detected" under load can be correctly attributed to host overload rather than mailbox corruption.
- **`health_check` decomposed into independent verdicts (C1)** plus **write-path + MCP-decode selftests (C2/C3).**

---

## [v0.3.2](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.2) — 2026-05-21 **[Release]**

**Fixes the `--no-auth` write regression that broke ntm-spawned sessions** ([#131](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/131)).

`am serve-http --no-auth` is documented as "Disable bearer token authentication for this run (for local development)" — the v0.2.x contract being no auth required for *any* operation, reads and writes alike. v0.3.0/v0.3.1 regressed this: every mutating MCP tool call (`ensure_project`, `register_agent`, `send_message`, …) returned HTTP 403 Forbidden while read tools returned 200, breaking every ntm-spawned session that hardcodes `am serve-http --no-tui --no-auth` (including ntm's own startup `ensure_project`).

- **Root cause**: `--no-auth` cleared only the bearer token, which disables the bearer/JWT gate but not the RBAC layer (`http_rbac_enabled` defaults true, default role `reader` is read-only). A change between v0.2.51 and v0.3.0 incidentally flipped the `http_allow_localhost_unauthenticated` default from `true` to `false`, so localhost requests stopped being classified `is_local_ok` and RBAC began 403-ing every write tool.
- **Fix**: `--no-auth` now also enables `http_allow_localhost_unauthenticated` for that run, restoring the documented v0.2.x semantics. The global default stays `false`, so authenticated `serve-http` runs are unaffected, and `allow_local_unauthenticated` still requires an actual local peer address and rejects forwarded headers — remote callers remain unauthenticated-denied even under `--no-auth`.

---

## [v0.3.1](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.1) — 2026-05-20 **[Release]**

**Windows is now a fully-built platform** (`x86_64-pc-windows-msvc`), restoring 5-platform coverage. v0.3.0 shipped 4 platforms because the TUI and the `am doctor` subsystem didn't compile for Windows; this release ports both:

- **TUI**: `mcp-agent-mail-server` now selects frankentui's crossterm-compat backend (`Program::with_config`) on non-Unix targets, since the native `ftui-tty` backend is `#[cfg(unix)]`. `ftui-tty`/`nix`/`native-backend` are gated to `[target.'cfg(unix)']`; `crossterm-compat` is used on Windows.
- **`am doctor`**: new `doctor::platform` module centralizes the cross-platform mutation/backup primitives. The Unix paths are byte-identical; the Windows equivalents preserve the doctor's hardened guarantees — reparse-point refusal (the `O_NOFOLLOW` symlink-swap defense), fd-based permission setting, deterministic UTF-16 path hashing, and NTFS symlinks. All 45 Unix-only doctor sites now route through it or are cfg-gated.
- **PID liveness on Windows** uses a conservative "assume alive unless positively dead" fallback (no `unsafe`/FFI, honoring the workspace `#![forbid(unsafe_code)]`), so the doctor never reclaims a lock from a process it cannot confirm dead.

No Unix behavior changes. Same code, now cross-platform.

---

## [v0.3.0](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.3.0) — 2026-05-20 **[Release]**

First minor-version release. Consolidates all development since v0.2.46 (the prior CHANGELOG-versioned release) and supersedes the unpublished in-tree 0.2.47–0.2.54 version bumps. Headline changes:

- **`am doctor` world-class self-healing surface** matured through the pass-35 series: dozens of new failure-mode (FM) detectors graduated from detect-only to reversible, hash-witnessed mutations (`Op::WriteFile` / `Op::Chmod` / `Op::Rename`) routed through the single `mutate()` chokepoint — covering archive-state, db-state, mcp-config, guard-install, secrets/env, identity/contacts, and runtime-process failure modes. See the per-FM dispatcher detail below.
- **Search V3 refactor + v24 migration** dropping the recipient-cascade trigger, with search-dialect rollout and `git_binary` hardening.
- **Write-behind-queue durability hardening**: storage refuses new writes after the WBQ exhausts its retries, recoverable via `am doctor repair`; the messages id allocator now advances past the archive at startup and post-reconstruct.
- **Installer hardening** against PEP 420 namespace spoofing in Python detection.

### `am doctor` — per-FM dispatcher surface (passes 14-32)

The world-class doctor surface (added in commit `641990d8`, hardened in passes 1-13) gained a registry-backed per-FM dispatcher across passes 14-32. Every entry below is reachable from the CLI via `am doctor ...` or the library API in `crates/mcp-agent-mail-cli/src/doctor/`.

**New verbs** (handbook count: 8 → 15)

- `am doctor fixers [--format json|table]` — enumerate the FM registry (pass-14). JSON envelope schema `1.0`; table renderer for TTY.
- `am doctor fix --only <fm-id>` — invoke a single registered FM through `mutate()` with full chokepoint guarantees (pass-15). Replaces the legacy multi-detector flow for targeted recovery.
- `am doctor fix --only <fm-id> --list` — detect a single FM, no chokepoint exercised (pass-16). ~10× cheaper than `--dry-run`.
- `am doctor fix --list` (without `--only`) — detect every registered FM in one round-trip (pass-24). Emits a `{ mode: "list_all", per_fm: [...], skipped: [...] }` envelope; `skipped[]` carries FMs missing required inputs with the missing-field name.
- `am doctor explain <id>` registry fallback (pass-23) — when no recent run includes the id, falls back to `fixers::registry()` and emits the static `FixerSpec` under `mode: "registry"`. Agents can `explain` any registered FM cold without first running `--fix`.

**FM registry** (9 entries as of pass-28)

| FM id | Severity | Op | Subsystem |
|-------|----------|----|-----------|
| `fm-archive-state-files-missing-doctor-gitignore-entry` | P2 | `Op::AppendFile` | archive_state_files |
| `fm-archive-state-files-stale-archive-lock-from-dead-pid` | P1 | `Op::Rename` | archive_state_files |
| `fm-archive-state-files-stale-head-or-ref-update-lock` | P2 | `Op::Rename` | archive_state_files |
| `fm-db-state-files-world-readable-storage-db` | P0 | `Op::Chmod` | db_state_files |
| `fm-doctor-state-files-dangling-latest-symlink` | P2 | `Op::SymlinkAtomic` | doctor_state_files |
| `fm-environment_toolchain-known-bad-git-no-override` | P0 | detect-only | environment_toolchain |
| `fm-mcp-config-files-wrong-http-url-or-scheme` | P1 | `Op::WriteFile` | mcp_config_files |
| `fm-runtime-processes-stale-listener-pid-hint` | P1 | `Op::Rename` | runtime_processes |
| `fm-secrets_env_state-bak-tokens-readable` | P1 | `Op::Chmod` | secrets_env_state |

Op coverage at FM level: 6 of 7 canonical Ops (Rename×3, Chmod×2, WriteFile×1, AppendFile×1, SymlinkAtomic×1, detect-only×1). `Op::DbExec`/`Op::DbMigrate` remain stubbed in the chokepoint pending `DbConn` plumbing.

**Capabilities envelope** (`am doctor capabilities --json`)

- Pass-17 added `fm_fixers: Vec<FixerSpec>` and `fm_fixer_count: usize` so agents discovering the contract see the per-FM registry without a second call to `am doctor fixers`. The pre-existing `fixers[]` field continues to enumerate the legacy multi-detector flow.

**Drift-class closures** (three distinct duplicated-source-of-truth bugs fixed)

- Pass-18: `world_readable_token_bak::BACKUP_SUFFIX_HINTS` promoted to `pub`. Handler's candidate-discovery list now references the module's canonical const directly — broadening the detector's accept-set automatically broadens the handler's enumeration.
- Pass-19: `DispatchInputs.stale_seconds: u64` → `stale_seconds_override: Option<u64>`. Each stale-* FM now uses its own canonical `DEFAULT_STALE_SECONDS` (300/120/600s) instead of all inheriting archive-lock's 300s. Metamorphic drift test plants a 200s-old HEAD.lock and asserts ref-lock's 120s default flags it (pre-pass-19 the unified 300s would have missed).
- Pass-20: `known_bad_git_no_override` now consults `mcp_agent_mail_core::git_binary::match_known_bad` instead of a hardcoded `["2.51.0"]` list. Operators extending `AM_EXTRA_KNOWN_BAD_GIT_JSON` automatically get the new entries flagged by `--only`; `KnownBadEntry.code` (e.g. `GIT_2_51_0_INDEX_RACE`) surfaces in finding evidence.

**Chokepoint sovereignty** (pass-21, pass-22)

- Pass-21 lifted `runs::ensure_gitignore_entry` into a proper FM-level fixer (`missing_gitignore_entry`) routed through `Op::AppendFile`, so the operation is verbatim-backed-up, hash-witnessed in `actions.jsonl`, and reversible via `am doctor undo`.
- Pass-22 removed the side-effect call to `runs::ensure_gitignore_entry` from `handle_fix_only`. Unrelated `--only` invocations no longer silently mutate `.gitignore` (the regression test `dispatch_only_unrelated_fm_does_not_touch_gitignore` pins this).

**Test infrastructure**

- Pass-26: `dispatch_only_handles_every_registered_id` + `detect_only_handles_every_registered_id` iterate `fixers::registry()` and pin the invariant that every registered FM has matching dispatcher arms. Catches future "added to registry but not dispatched" regressions.
- Pass-27: `doctor_handbook_contract.rs` (4 tests) pins the handbook's verb count, required topics (`mutate()`, `actions.jsonl`, `.doctor/runs/`, etc.), and per-FM workflow recipe.
- Pass-29: `doctor_cli_smoke.rs` (5 tests) invokes the `am` binary via `std::process::Command` and verifies the JSON envelopes agents actually see (`fixers --format json`, `fix --list --json`, `explain` registry fallback, exit-code 64 for unknown ids, `fixers --format table` human readability).
- Pass-31 + pass-32: `doctor_fm_round_trip.rs` (5 tests) asserts the full `plant → fix → undo → byte-identical` lifecycle for each distinct auto-fixable Op pattern (Rename, Chmod, AppendFile, WriteFile, SymlinkAtomic) at the FM-dispatch boundary.

Test totals across the doctor surface (per-package, hermetic):

| Suite | Tests |
|-------|-------|
| `doctor_fix_only_integration` | 16 |
| `doctor_capabilities_contract` | 9 |
| `doctor_cli_smoke` | 5-8 |
| `doctor_fm_round_trip` | 5 |
| `doctor_handbook_contract` | 4 |
| `doctor_explain_fallback` | 3 |
| `doctor_selftest_integration` | 1 |
| Module tests across `fixers/*` | 60+ |

**AGENTS.md refresh** (pass-30)

`AGENTS.md`'s `am doctor` section grew from an 8-verb table to a 15-verb table, plus a new per-FM registry table (all 9 entries) and a new per-FM workflow recipe walking through enumerate → list-all → list-one → dry-run → fix → undo.

### Bug fixes

- **`am doctor` reports listener CPU samples for verified Agent Mail servers
  whose process identity is not kill-safe**
  ([#103](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/103)).
  `collect_doctor_server_runtime_diagnostics` previously reused the kill-safe
  listener PID resolver for read-only CPU sampling. That resolver intentionally
  refuses listener PIDs unless they carry an explicit Agent Mail signature or a
  current PID hint. Doctor diagnostics now use a separate
  `doctor_listener_sample_pids` helper that samples any listener PID once
  `check_port_status` has confirmed the listener belongs to an Agent Mail
  server, and rejects `Free` / `OtherProcess` / `Error`. Kill semantics are
  unchanged. Six new unit tests cover the selection matrix.
- **`am doctor reconstruct` preserves cross-project canonical id collisions
  instead of silently dropping them**
  ([#104](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/104)).
  Reconstruct previously dedup'd canonical message ids globally, so two project
  archives that independently coined frontmatter `id=N` would lose the second
  message. Now distinguishes same-project duplicates (skip, unchanged) from
  cross-project canonical-id collisions (preserve under a generated DB id and
  record a warning naming both `project_id`s). New
  `cross_project_canonical_collisions` counter on `ReconstructStats`,
  `finalize_cross_project_canonical_collision_warnings` to summarize when
  collisions exceed the per-occurrence sample limit, and an integration test
  driving the full reconstruct pipeline with two project archives sharing
  `id=7`.
- **`am self-update` now prints the official installer one-liner on every
  download or replacement failure**
  ([#102](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/issues/102)).
  Pre-`v0.2.47` binaries on macOS arm64 cannot reliably bootstrap to the fixed
  updater because their baked-in updater hits HTTP 400 / stalls on the
  checksum fetch. Those binaries cannot be patched retroactively, but every
  future self-update failure now surfaces a copy-pasteable
  `curl … install.sh | bash -s -- --version vX.Y.Z --verify` command pinned
  to the requested version, with a v-prefix-stripping helper to avoid
  `vv0.2.50` foot-guns. Two regression tests pin the prefix-stripping
  behavior.

### Performance

- **Archive perf 3 completion-debt now has a baseline/delta artifact pipeline**
  (`br-8qdh0.3`, follow-up to `br-8qdh0.6`). Added the `br-q8yaa`
  capture-and-delta scripts plus a lightweight e2e contract so future archive
  write fixes can publish `baseline_pre_fix_*`, `baseline_post_fix_*`, and
  `fix_delta.json` artifacts covering batch-1, batch-10, batch-100,
  batch-1000, single-attachment, and 30-agent-stress points.

---

## [v0.2.46](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.46) — 2026-04-20 **[Release]**

94 commits since v0.2.45 | [Compare](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.2.45...v0.2.46)

Rolls up the git 2.51.0 concurrency hardening epic (`br-8ujfs`), ATC learning-loop
closure (`br-bn0vb`), TUI UX surfaces (`br-bb0gt`), MCP protocol-compliance coverage
(`br-a2k3h`), and five rounds of review-driven fix sweeps (`review-r1` through
`review-r5`). Tail of the release adds three post-epic git child-reap / retry fixes
and a storage ref-classification bug fix.

### Git 2.51.0 Concurrency Hardening (`br-8ujfs` epic)

- Foundation + data-driven known-bad git version catalog; `am doctor check` surfaces
  a `GIT_2_51_0_INDEX_RACE` finding (exit code 3 in CI mode) when the system git is
  flagged. See `docs/RECOVERY_RUNBOOK.md#git-2-51-0-index-race`.
- `AM_GIT_BINARY` override plumbed through every in-process git shell-out path
  (guard, share export, reservation activity probes, project identity detection).
- Pre-push hook handler wraps all three `get_push_paths` git calls in the SIGSEGV
  retry wrapper with bounded backoff/jitter aligned to `core::git_cmd::jitter_ms`.
- New `scripts/git-with-amlock.sh` wrapper for external tools and editors to honor
  the same per-repo `flock` sentinel mcp-agent-mail uses in-process.
- `am doctor fix-orphan-refs` command (F1/F3): scans for refs orphaned by the
  2.51.0 index race and can prune or archive them with `--dry-run` / `--apply`.
- Selected hot-path git operations migrated from shell-out to libgit2 (C2/C3/C4/C7)
  with a parity harness (`C5` removes the legacy `read-tree` path).
- Auto-repack schedule (F4) + B5 wrappers + D1/D2 lint guards against adding new
  un-wrapped git shell-outs.
- Docs: A6 baseline script, H2 verification runbook, README "Known-bad git
  versions" table, AGENTS.md external-git coordination section.

### ATC Learning Loop (`br-bn0vb` epic)

- v17 schema surface (`br-bn0vb.28`): additive migrations for the ATC leader-lease
  table, ATC privacy classification columns on `atc_experiences`, and rollup
  snapshot metadata storage. Upgrade tests prove fresh/latest convergence, pre-v17
  row preservation with default backfill, and archive reconstruction coverage.
- v22 compacted-history baseline columns so post-retention refreshes keep their
  stratum stats intact (`br-bn0vb`).
- Live snapshot wiring: `am robot atc` (`br-bn0vb.12`), TUI ATC screens
  (`br-bn0vb.13`), and E2E learning-loop closure tests (`br-bn0vb.14`).
- Retention + replay APIs (`br-bn0vb.5`), retention soak harness (`br-bn0vb.16`),
  `am atc explain` decision debugger (`br-bn0vb.30`), and `am atc simulate`
  dry-run CLI (`br-bn0vb.31`).
- Build-slot ATC observations wired (`br-bn0vb.8`); rollout disclaimer retired
  (`br-bn0vb.17`).

### TUI UX (`br-bb0gt` epic)

- Context-aware TUI help surfaces (`br-bb0gt.2`).
- Agent health scoring surfaces in the TUI (`br-bb0gt.5`).
- Feature flag registry scaffolding (`br-bb0gt.3`).
- Cross-epic E2E integration suite (`br-bb0gt.4`).

### MCP Protocol + E2E Coverage

- MCP protocol compliance coverage added (`br-a2k3h.8`).
- E2E harness fails fast when the server binary build fails (`br-blnuh`).
- Cross-epic integration suite added (`br-bb0gt.4`).

### Review Sweeps (r1 → r5)

- **review-r1**: 3 clippy lints across core + server; histogram metric helper
  hardening; 5 surface findings.
- **review-r2**: clock skew + poison recovery in ATC event log; stale ATC resolve
  rejection; agent-scoped ATC conflict focus.
- **review-r3**: reservation outcome eviction per-agent fallback cache; ambiguous
  TUI snapshot backfill fix; hide unrelated focused ATC rows; sweep-complete
  lint/style/test polish.
- **review-r4**: null share config treated as missing; malformed share bundle
  config rejected; root commits included in guard pre-push checks; skew-protected
  core timestamps; drop-close regression test for queries; mailbox verdict
  formatting.
- **review-r5**: saturating_sub on commit-time delta; contact TTL clamp +
  warn-on-clamp in renew; ShadowMetrics latency-delta arithmetic hardened;
  robot timestamp math hardened; mcp-agent-mail-server clippy backlog cleared.

### Bug Fixes

- **Storage** — `ref_category` no longer misclassifies `refs/stashy/*` as
  `SafeToPrune` (5b3b01c3). `SAFE_PREFIXES` was missing the trailing slash on
  `"refs/stash"`, so non-standard refs like `refs/stashy/foo` or
  `refs/stash-backup` could be auto-pruned by `am doctor fix-orphan-refs --apply`.
- **CLI + guard + core** — zombie-leak / SIGSEGV retry tail (bfc2d913, 5ba093de,
  b697c1be, 057fdde0). Three separate paths in the doctor git-version prober,
  pre-push hook handler, and guard backoff were reaping children on normal exit
  but leaking on `try_wait` / stdin-write error paths. All now force-reap before
  propagating the error. Jitter formula + doc comments aligned.
- **DB** — probe paths now treat WAL-recovery errors as retryable-unhealthy
  rather than hard errors (16cbc162); benign WAL-too-small no longer flips the
  verdict to Broken (67116e6a).
- **Core + server + CLI** — pipe-deadlock drain fix, doctor-orphan-refs rotation
  ordering, startup port probe hardening, DB agent-visibility probe, git 2.51.x
  distro-variant detection (ac012b0d).
- **Server** — bounded backup rotation; narrow test-fixture path guard;
  cargo-test-harness predicate (61609559).
- **Atc-rollup** — preserve compacted baseline fields across the canonical
  snapshot payload (3f378dfb); use `AtcRollupSnapshotRow` + full compacted-baseline
  columns on restore upsert (d4ad92b3); silence rollup-refresh WARN spam
  (01a2e7c5).
- **DbConnGuard sweep** — wrap on-demand DB connections across mail-ui TUI poller
  (003df507), ATC tool-metrics/tools/resources probes (076992a3), mcp-share deploy
  quick_check + schema-validation probes (4c12a22f), observability-sync drops
  (a2493b11), and mailbox-verdict schema probe (dc6e9856).
- **Mailbox verdict** — decisive corruption beats recovery-lock precedence in
  `compute_state_from_probes` (94ddf38d); archive-backed empty schemas detected
  in fast mode via `ArchiveStatePresence` (0d3e19b4).
- **TUI messages** — autogenerated coordination messages (file reservations,
  contact requests, system notifications) hidden by default (a8fe7358).
- **Metrics** — `tantivy_last_update_us` now uses raw wall-clock, not the
  skew-protected clock (143c067a).
- **Setup** — propagate CSPRNG failures instead of silently returning empty or
  panicking tokens (57120a21).
- **Health** — `/health` body distinguishes recovering from corrupt (f49ffb65);
  `/health/durability` regression net added (36fdaed6).
- **Service** — systemd restart on re-install so the new unit takes effect
  (582b6ccd); macOS launchd `ThrottleInterval=30` to match systemd `RestartSec`
  (28bb678c).
- **Install** — capture service status output unconditionally in readiness-check
  failure path (5c07bb28); thread bearer token through `setup_claude_code_mcp_via_cli`
  (fb8d372d); clarify Claude Code vs Claude Desktop candidate-scan comment (e0607707).

### Performance

- **Archive batch write performance fixed** (`br-8qdh0.6`). Warm `batch-100`
  message writes now measure ~238ms p95 and ~242ms p99, improving the README
  historical baseline from roughly 1076ms p95 to an under-budget steady-state path.
- **Archive read path baselines characterized** (`br-8qdh0.13`).
- Artifacts: perf baselines refreshed from the 2026-04-18 rerun (e6bf19ac);
  legacy archive-baseline, flamegraph, and extended-dim perf files untracked
  (1603412b).

### Documentation

- **Documentation alignment sweep completed** (`br-o217s.7`). Final consistency
  checks removed stale count phrasing from the operator docs, updated the
  rollout playbook to the current 37-tool / 25-resource surface, clarified
  legacy incident notes as pre-16-screen historical artifacts, and kept the
  conformance audit/README aligned with the live router.
- **Reality-check epilogue completed** (`br-ldpdv`). Re-ran the post-epic audit
  against the live repo surface, confirmed the five original reality-check epics
  are closed, fixed deferred-browser doc drift so `/mail/ws-state` stays
  documented as a supported robot/TUI polling endpoint while `/web-dashboard/*`
  and `/mail/ws-input` remain deferred.

### Deferred

- **Browser TUI mirror and WASM frontend deferred** (`br-il53l`). After
  evaluating the ship-or-retire decision (br-il53l.1), the browser TUI mirror
  (`/web-dashboard/*`, `/mail/ws-input`) and the standalone
  `mcp-agent-mail-wasm` crate are deferred indefinitely. All six browser-mirror
  HTTP endpoints now return `501 Not Implemented` with a pointer to
  `docs/SPEC-browser-parity-contract-deferred.md`. The shared `/mail/ws-state`
  polling endpoint remains live for robot/TUI snapshot consumers and should not
  be treated as proof that browser parity shipped.
  - The `mcp-agent-mail-wasm` crate has been moved to `experimental/` and
    removed from workspace members.

### Style / Internals

- Cargo fmt + `const fn` / `#[must_use]` hardening sweep across core, server,
  tools (fd72998e).
- `db/atc_queries` rustfmt + naming consistency pass across the rollup hot path
  (df9b1492).
- `.gitignore` narrowed `test_*.rs` re-include and added `atc-bench` /
  `target-local` / `target-review` dirs (bfbb2cb7).

---

## [v0.2.45](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.45) — 2026-04-18 **[Release]**

Re-pin of `asupersync` to commit 310ff61f and version bump. See compare view for the
full content delta against v0.2.42.

---

## [v0.2.43](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.43) — 2026-04-17 **[Tag only]**

## [v0.2.44](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.44) — 2026-04-18 **[Tag only]**

---

## [v0.2.42](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.42) — 2026-04-16 **[Release]**

Fixes Windows-native `am.exe serve-http` startup (#93) and a related side-effect that
silently corrupted MCP client configs on every failed boot.

### Bug Fixes

- **Windows native `am.exe serve-http` was unusable** (#93). On a fresh Windows install
  with no prior `~/.mcp_agent_mail_git_mailbox_repo`, startup crashed with
  `unable to open database file: 'C:/\\'` (os error 161, `ERROR_BAD_PATHNAME`).
  Root cause: `fs::canonicalize` on Windows returns a `\\?\C:\…` UNC verbatim path;
  embedding it into `sqlite:///{path.display()}` produced a URL whose literal `?` was
  then split by the query-string parser, truncating the path to `/\\` (3 bytes).
  - The URL parser (`sqlite_path_component`) now skips `?` markers that are part of a
    `\\?\` UNC verbatim prefix.
  - URL construction goes through a new helper, `disk::sqlite_url_from_path`, that
    strips the UNC prefix and normalizes separators to `/`.
  - The parser also peels a stray leading `/` before a Windows drive letter
    (`/C:/...` → `C:/...`).
- **Failed `serve-http` startup silently rewrote MCP client configs** to point at the
  port that never opened (#93 secondary). The setup-self-heal step now runs *after*
  the startup preflight passes — a crashed boot leaves Codex/Gemini/Claude Code MCP
  configs untouched.

### Internals

- New helper: `mcp_agent_mail_core::disk::sqlite_url_from_path(&Path) -> String`. Use
  this everywhere a SQLite database URL is built from a `Path` instead of
  `format!("sqlite:///{}", path.display())`.
- Runtime callsites updated to use the helper:
  `Config::from_env` default `database_url` derivation,
  `pool.rs::capture_automatic_recovery_bundle`,
  `mcp-agent-mail-tools::lib` snapshot pool setup,
  `mcp-agent-mail-tools::resources` snapshot pool setup.

---

## [v0.2.41](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.41) — 2026-04-16 **[Release — Latest]**

Dependency refresh aligning with latest franken* sibling-repo versions.

### Dependencies

- Bump `ftui*` family from 0.3.0 to 0.3.1 (frankentui)
- Bump `frankensearch-core` from 0.1.1 to 0.1.2
- Bump `frankensearch-embed` from 0.1.2 to 0.1.3
- Bump `frankensearch-index` from 0.1.1 to 0.1.2
- Bump `toon` (tru) from 0.2.0 to 0.2.2
- Bump `beads_rust` from 0.1.38 to 0.1.42
- Bump `franken-agent-detection` from 0.1.0 to 0.1.3

---

## [v0.2.40](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.40) — 2026-04-16 **[Release]**

Minor timestamp-normalization and attachment-badge fixes. See commits c3b26a77, 03516ddc, b1e4ddd7, 0baa17f4.

---

## [v0.2.39](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.39) — 2026-04-12 **[Release]**

81+ commits since v0.2.38 | [Compare](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.2.38...v0.2.39)

Comprehensive security hardening, FrankenSQLite migration completion, orphaned-data resilience, and SQLite recovery sidecar infrastructure. This release makes Agent Mail significantly more robust against symlink escape attacks, crashed-agent data corruption, and production database recovery scenarios.

### Security Hardening

- Reject symlink escape attacks across all filesystem I/O surfaces: share bundles, deploy verification, archive paths, TUI persistence, crypto signing, PID hint files, and database paths
- Harden listener PID hint file writes against `AlreadyExists`/`PermissionDenied` race conditions with atomic retry
- Reject parent directory traversal (`..`) in TUI persist paths to prevent path escape
- Validate TUI preset names against empty/collision and reject symlinked DB paths in share operations
- Extend symlink-safe validation to age crypto, deploy history, and bundle export config paths
- Stop swallowing serde errors; fail hard on chmod errors in share operations

### FrankenSQLite Migration

- Complete FrankenSQLite migration: remove sqlmodel-sqlite/libsqlite3-sys C dependency
- Replace sqlite3 CLI usage in installer/scripts with FrankenSQLite-backed `am` tooling helpers
- Route file-backed ATC experience IO through canonical SQLite path
- Use `open_sqlite_file_with_lock_retry` instead of recovery opener for WAL checkpoint

### Orphaned-Data Resilience

- Comprehensive orphaned-agent, orphaned-project, and orphaned-sender resilience across all query and rendering paths (db, cli, server, tools, storage)
- Tolerate orphaned project metadata and recipient rows in inbound/outbound queries, mail explorer, and global inbox
- Trim agent names and drop blank entries during `recipients_json` sync
- Keep `recipients_json` visible when agent row is missing during reconstruct
- Route project resolution through `context::resolve_project` for synthetic-id tolerance

### SQLite Recovery & Sidecar Infrastructure

- SQLite recovery sidecar consolidation: stage-then-swap archive restore with rollback-journal awareness
- Mailbox health verdict with archive snapshot fallback for suspect live-db reads
- Transactional salvage merge and ATC schema repair migrations
- Embedded-database archive support with symlink-safe reset
- `am doctor` repair preservation improvements and temp artifact tracking

### Server & Web UI

- Staged static export pipeline with Ed25519 signing
- Auth-helper URL generation for inbox and unified-inbox client-side actions
- Consume mailbox verdict for primary read surface + `ack_filter` query param
- Parse repeated + comma-separated importance filter params for `/search`
- Convert `mail_claims.html` from layout-extending block to standalone partial
- Filesystem-first project resolution for archive routes
- Filtered archive directory scan with symlink-safe snapshot rebuilds

### CLI & Robot Mode

- Extended malformed-attachments sentinel to robot output + TUI attachment/message/thread views
- Safe atomic share-update pipeline with expanded robot mode
- Doctor sidecar cleanup, temp artifact tracking, and migrate open path
- Shared malformed-JSON sentinels + synthetic-project-id tolerance across tools/doctor/TUI

### Build & Infrastructure

- Updated frankentui dependency versions from 0.2.1 to 0.3.0
- Updated beads_rust dependency version from 0.1.14 to 0.1.38
- Conditional compilation fixes for tantivy benches and featureless builds
- Runtime warnings and documentation for concurrent mode snapshot drift (GH#65)
- Installer TOML config writer made idempotent with duplicate entry handling
- Install-local.sh added with jq-first JSON parsing

---

## [v0.2.13](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.13) — 2026-03-22 **[Release]**

8 commits since v0.2.12 | [Compare](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.2.12...v0.2.13)

Hardens Python-to-Rust migration and startup so installed `am` keeps using the migrated mailbox database instead of being hijacked by repo-local `.env` files. Also makes doctor/migration recovery much more tolerant of SQLite snapshot conflicts and stale legacy schema state.

### Changes

- Prefer installer-managed user config over working-directory `.env` files during startup and doctor flows
- Treat SQLite snapshot-conflict errors as recoverable so startup and doctor repair fall back into recovery instead of bailing out
- Reconcile legacy migration edge cases where `recipients_json` already exists or stale message FTS triggers still point at missing `fts_messages`
- Honor the documented ATC shrinkage cap when between-group variance collapses to zero instead of silently using uncapped full pooling
- Add a hermetic regression test that reproduces the exact hostile cwd `.env` override scenario and proves the installed database path still wins

---

## [v0.2.12](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.12) — 2026-03-21 **[Release]**

2 commits since v0.2.11 | [Compare](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.2.11...v0.2.12)

Dependency version bump for crates.io publish cascade. Packages the FrankenSQLite WAL compatibility fixes from v0.2.10 and v0.2.11 into a clean release with aligned workspace dependency versions.

### Changes

- Updated workspace dependency versions so all crates can be published to crates.io in the correct order ([b679466](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/b679466468648e09e3700c752c28f953f8242064))
- Updated Cargo.lock dependency versions ([b6819d8](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/b6819d8))

---

## [v0.2.11](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.11) — 2026-03-21 **[Release]**

1 commit since v0.2.10 | [Compare](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.2.10...v0.2.11)

Fixes the root cause of "database is busy (snapshot conflict on pages)" errors when installing on machines with existing Python mcp_agent_mail databases.

### Fix: Python Database Migration WAL Checkpoint

The migration checkpoint function was using FrankenSQLite (`FrankenConnection`) to open Python-created databases. FrankenSQLite cannot read C SQLite's WAL format because they use different page formats. When the Python database had uncheckpointed WAL pages, the migration copied the main file without those pages, leaving B-tree references to nonexistent pages.

- `checkpoint_sqlite_for_copy()` now uses C SQLite (`SqliteConnection`) to properly flush the Python WAL before copying ([12d5ed5](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/12d5ed5351596cac6a789c35a3320a21ee7558c3))
- `inspect_db_signature()` also uses C SQLite for robustness when examining Python source databases
- Installer `copy_sqlite_snapshot()` now fails hard if WAL checkpoint fails instead of silently producing a truncated copy
- Added `FramedCodec::with_frame_hooks` to asupersync gRPC codec

**Recovery**: `curl -fsSL ".../install.sh?$(date +%s)" | bash -s -- --version v0.2.11 --force`

---

## [v0.2.10](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.10) — 2026-03-21 **[Release]**

3 commits since v0.2.9 | [Compare](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.2.9...v0.2.10)

Fixes FrankenSQLite `BusySnapshot` crash-recovery bug that prevented `am` from starting after an unclean shutdown.

### Fix: FrankenSQLite BusySnapshot on Crash Recovery

During pager refresh, FrankenSQLite trusted the database header's `page_count` field without cross-checking the actual file size. A crash between growing the file and updating the header left `page_count` stale. On reopen, the MVCC snapshot boundary was set too low, rejecting the legitimately-committed page as a BusySnapshot conflict.

- Pager refresh now uses `max(header.page_count, file_size / page_size)` to include all physically-present pages ([3011762](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/3011762))
- Clippy compliance, dead code removal, and test modernization across all crates
- Also fixes `am doctor repair` hanging with the same error

---

## [v0.2.9](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.9) — 2026-03-21 **[Release]**

4 commits since v0.2.8 | [Compare](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.2.8...v0.2.9)

Bundles the v0.2.8 HTTP server deadlock fix with additional clippy/lint fixes and sibling dependency repairs.

### Changes

- Glob case sensitivity and ATC pattern counting logic fixes ([b1836d0](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/b1836d0))
- Clippy lint fixes for ATC labeling and VoI control ([118081b](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/118081b))
- Clippy and lint fixes across core, guard, and search-core crates ([ae3d572](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/ae3d57211ae18594784e17e654931f64ecc01a77))

---

## [v0.2.8](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.8) — 2026-03-21 **[Release]**

152 commits since v0.2.7 | [Compare](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.2.7...v0.2.8)

Largest release since v0.2.0. Introduces the ATC learning stack, fixes a critical HTTP server deadlock, overhauls the web dashboard, and lands hundreds of correctness and performance fixes.

### Critical Fix: HTTP Server Hang Under Concurrent Load

Fixed a compound deadlock that caused the HTTP server to become permanently unresponsive when multiple MCP clients connected simultaneously (e.g., Codex + Claude Code). Manifested as Codex timing out after 30 seconds, curl connecting but receiving 0 bytes, and `/health/liveness` hanging.

**Root cause** -- three interacting issues:

1. `dispatch()` was synchronous, blocking async worker threads on every JSON-RPC request while doing DB operations
2. ATC operator runtime auto-selected io_uring, causing `handle_reserve_ticket` D-state hangs in the kernel
3. `push_event()` used `std::thread::sleep()` in the HTTP handler's async context, blocking workers for up to 14ms per request

**Fixes**:

- `dispatch()` offloads sync router/DB work to `spawn_blocking` ([c406943](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/c406943))
- ATC operator runtime explicitly uses epoll reactor, eliminating io_uring kernel hangs
- HTTP handler uses `push_event_async()` instead of blocking `push_event()`
- HTTP runtime configured with a dedicated blocking thread pool

### ATC (Agent Traffic Control) Learning Stack

A complete causal inference and adaptive coordination engine, extending the ATC module introduced in v0.2.7 with a full learning stack built across 14+ modules:

- **Experience data model**: experience tuple data model, learning baseline, schema migration ([df0071b](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/df0071b))
- **14 learning modules**: labeling, risk budgets, regime detection, adaptation policies, and more ([7271588](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/7271588))
- **Experience persistence**: queries, runtime integration, system health display ([b85aeae](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/b85aeae))
- **Effect semantics**: preconditions, cooldown, escalation, semantic messages, family-based messaging ([7f29595](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/7f29595), [6f96266](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/6f96266))
- **Policy promotion**: doubly-robust evaluation, confidence sequences ([edb871b](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/edb871b))
- **VoI control**: value-of-information, identifiability debt, safe experiment design ([52dbff7](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/52dbff7))
- **User surfaces**: state taxonomy, noise control, safe defaults, golden workflows ([46da9f0](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/46da9f0))
- **ATC integration**: engine wired into server runtime with 6 alien-artifact tracks ([206bb26](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/206bb26))
- **TUI ATC dashboard**: agent/decision/detail panels with screen registry integration ([8d32023](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/8d32023), [65ea16c](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/65ea16c))
- **Operator telemetry**: unified tick+summary, enriched operator telemetry, heap-scheduled review loop ([b746eb3](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/b746eb3), [d1cb310](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/d1cb310))
- **Numerical stability fixes**: overflow, unsafe subtraction, shrinkage bias, DR variance, e-process predictability, burst-rate false-positive floor ([cdbc31d](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/cdbc31d), [2b3fde2](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/2b3fde2), [43e94e6](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/43e94e6), [d5e5f15](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/d5e5f15))

### Web Dashboard Overhaul

- Full HTML/JS client with screen metadata and delta streaming ([6654f2d](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/6654f2d))
- `/stream` endpoint with long-poll, delta journal, and viewer tracking ([158b323](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/158b323))
- Artifact-graph traceability, policy bundles, and effect plans for ATC ([8224148](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/8224148))
- Conflict graph management, liveness feedback tracking, pattern-overlap detection ([5021045](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/5021045))

### Messaging and Identity

- Exposed `list_agents` MCP tool and pinned service install paths ([b848567](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/b848567))
- Identity module expansion and reconstruct overhaul ([09f114b](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/09f114b))
- Schema expansions and search service query capabilities ([1ccd3fb](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/1ccd3fb))
- TUI compose view expansion ([ed4a8ab](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/ed4a8ab))
- Native SQLite sync inbox queries and CLI direct-check path refactor ([402b4de](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/402b4de))
- Local `send_message` fallback, reconstruct expansion, ATC routing refinements ([17be55a](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/17be55a))

### Performance

- Replace O(n^2) `Vec::contains` dedup with `HashSet` in recipient handling ([943d398](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/943d398))
- `Vec` to `VecDeque` for bounded collections across DB, server, and search-core ([7c0e4d6](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/7c0e4d6), [5b081b9](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/5b081b9), [b40d9ac](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/b40d9ac))
- Eliminate unnecessary string allocations in case-insensitive comparisons ([0b14d24](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/0b14d24))
- Byte-level ASCII lowercasing for sort comparisons ([bcddf21](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/bcddf21))
- Raise Tantivy writer arena from 3MB to 15MB minimum ([4de5d7b](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/4de5d7b))
- Batch `mark_messages_read` eliminates N+1 in `fetch_inbox` ([9e5e468](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/9e5e468))
- Arc-share cached rows, batch `inbox_stats` rebuild ([bed67a2](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/bed67a2))
- BTreeMap reservation index, dedup thread IDs, canonicalize-once attachments ([8f8a494](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/8f8a494))
- Sampled write maintenance on hot reads to reduce lock contention ([f0706fa](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/f0706fa))
- Indexed reservation conflict detection with BTreeMap prefix lookups ([1d9265f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/1d9265f))
- Amortize base-dir canonicalize in `process_attachments` ([eacc4f9](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/eacc4f9))

### Security

- Untrack MCP config files containing bearer tokens ([89f5e9b](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/89f5e9b))
- SVG XSS prevention in share pipeline ([d83cdfd](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/d83cdfd))
- 1MB file-size limit for reservation JSON in archive scanner ([1eb10dd](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/1eb10dd))
- 50MB safety limit on message file reads ([ae88f77](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/ae88f77))
- Skip all symlinks during ZIP bundle collection to prevent directory traversal ([c7107b3](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/c7107b3))
- Harden bundle security and normalize GitHub repo detection ([d8b308b](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/d8b308b))
- XSS regression tests and pre-computed thread URLs ([28f51ab](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/28f51ab))
- Remove client-side markdown fallback to harden XSS surface ([6551984](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/6551984))

### Correctness

- `saturating_sub` for all timestamp arithmetic across core, ATC, and CLI ([df98813](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/df98813), [2b890e3](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/2b890e3), [0f78f01](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/0f78f01))
- Preserve error context in 11 `map_err(|_|)` lock-poisoning handlers ([0e68b09](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/0e68b09))
- Replace `unreachable!()` with error return in coalesce joiner on leader panic ([711339a](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/711339a))
- Unicode-width for correct table column alignment with CJK and emoji ([a057d74](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/a057d74))
- Fix dotenv parser emitting literal backslash before escaped char ([94d9e5b](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/94d9e5b))
- Fix integer overflow, f64 Infinity injection, and cleanup race condition ([ab139d5](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/ab139d5))
- Rebuild `inbox_stats` from ground truth, fix S3-FIFO cache leak ([57eeedd](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/57eeedd))
- WASM error handling for HTTP poll init, WebSocket wait, and bootstrap ([a66895f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/a66895f))
- Database connection lifecycle management improvements ([4043bea](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/4043bea))
- Missing v3 timestamp migrations for `message_recipients`, `agent_links`, and `project_sibling_suggestions` ([ec662d8](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/ec662d8))
- BOCPD input validation, recovery hardening, snapshot PK fix ([d83cdfd](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/d83cdfd))
- Age encryption pre-flight checks and robot batch-size controls ([55a9c8f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/55a9c8f))

---

## [v0.2.7](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.7) — 2026-03-16 **[Release]**

53 commits since v0.2.6 | [Compare](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.2.6...v0.2.7)

Major expansion introducing the ATC (Agent Traffic Control) module, XDG Base Directory support, comprehensive security hardening, and S3-FIFO cache improvements.

### ATC (Agent Traffic Control) Module

The foundational ATC infrastructure -- a runtime coordination engine for managing agent interactions:

- **Decision core**: martingale-based anomaly detection, calibration guard, conflict graph, liveness feedback ([bf23258](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/bf23258))
- **CalibrationGuard**: safe-mode policy engine for throttling aggressive agents ([0952c27](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/0952c27))
- **Load router**: learning-augmented capacity model for request distribution ([22b5625](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/22b5625))
- **Predictive coordination**: intelligence layer for proactive conflict avoidance ([7221f97](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/7221f97))
- **Advanced algorithms**: VCG mechanism design, queueing theory, PID controller ([b870d8f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/b870d8f))
- **Robot CLI**: `am robot atc` subcommand for ATC status queries ([aeacb1a](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/aeacb1a))
- **Server integration**: ATC module wired into server runtime, e-value overflow guard ([9ba101f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/9ba101f), [e708241](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/e708241))
- **E2E testing**: test script, load router tests, 147 total ATC tests with 29 edge case tests ([5f4404d](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/5f4404d), [f028279](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/f028279))

### Security Hardening

- Crypto passphrase leak prevention, SQL identifier escaping, Unicode path folding ([badeec3](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/badeec3))
- Harden PID hint file against symlink TOCTOU attacks ([efb4f58](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/efb4f58), [dc64384](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/dc64384))
- systemd TOCTOU fix, unit file parsing, PID hint timestamps ([965364c](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/965364c))
- SQL identifier validation to prevent injection via table aliases ([9ed3ec8](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/9ed3ec8))

### Search and Caching

- SQL plan search for Agent/Project doc kinds, cursor pagination, query facets ([f1a202d](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/f1a202d))
- S3-FIFO cache sequence tracking to prevent ghost entry amnesia ([f9154d4](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/f9154d4))
- Increased cache capacities and `CompiledPattern::cached()` for hot-path pattern compilation ([e90e95d](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/e90e95d))

### CLI and Operations

- XDG Base Directory spec support with backward compatibility ([722d91f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/722d91f))
- Composite tmux pane IDs to prevent collisions in multi-session setups ([b19147e](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/b19147e))
- Auto-stop conflicting systemd service before launching interactive TUI ([3313205](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/3313205))
- Enriched PID hint files with executable path for robust process identity ([1f08ef8](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/1f08ef8))
- Robot attachments read path and hardened query patterns ([5168fa1](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/5168fa1))
- Generalized managed service conflict detection for systemd and launchd ([5deedc5](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/5deedc5))

### Database and Server

- Project boundary enforcement in `get_messages_details_by_ids` ([0b18c8a](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/0b18c8a))
- Cache-bypassing agent lookup, named columns for inbox, connection leak fixes ([304ae54](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/304ae54))
- Cached identity resolution, binary search for name validation ([689bce3](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/689bce3))
- Deadlock detection perf, TUI safety, HTML escaping in tests ([646a9d6](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/646a9d6))
- Denormalize `recipients_json` on message insert ([45052f1](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/45052f1))
- WBQ fallback paths and synchronous fallback when WBQ is unavailable ([b51578f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/b51578f), [1dbad33](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/1dbad33))
- Service install hardening and port-kill safety ([df11d13](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/df11d13))

---

## [v0.2.6](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.6) — 2026-03-14 **[Release]**

3 commits since v0.2.5 | [Compare](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.2.5...v0.2.6)

Performance-focused patch release targeting TUI responsiveness and static file security.

### TUI Performance

- Throttle full DB snapshots when `PRAGMA data_version` is unavailable, reducing unnecessary I/O ([2f2e92c](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/2f2e92c))
- Extend poller sleep interval when `PRAGMA data_version` unavailable ([2a3c2ca](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/2a3c2cad04ace770930fdf480caf257be14c158a))

### Security

- Harden static file serving against symlink traversal; deduplicate dashboard footer widgets on dense surfaces ([f4f9a39](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/f4f9a39))

---

## [v0.2.5](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.5) — 2026-03-14 **[Release]**

3 commits since v0.2.4 | [Compare](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.2.4...v0.2.5)

Patch release fixing project-qualified agent identity and TUI theme correctness.

### Changes

- Project-qualified agent identity, theme cache correctness, and dispatch hardening ([b752fff](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/b752fff))
- Reformat agents screen for rustfmt compliance; update tests for project-qualified identity ([9a98f4b](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/9a98f4b))

---

## v0.2.4 — 2026-03-13 **[Tag only]**

59 commits since v0.2.3 | [Compare](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.2.3...v0.2.4)

Major hardening release focused on symlink security, SQLite disaster recovery, installer robustness, and cross-project message isolation.

### Symlink Security Audit

Comprehensive symlink-safe filesystem traversal across the entire codebase:

- SQLite backup/recovery hardened against symlink traversal ([5e7cddc](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/5e7cddc))
- Guard plugin rewritten to read archive directly, hardened against symlinks ([c99cc0d](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/c99cc0d))
- Symlink-safe static file serving via `O_NOFOLLOW` ([9935a20](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/9935a20))
- Bundle export and deployment hardened against symlink traversal ([6072f6e](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/6072f6e))
- Consolidated `PRAGMA` checks and explicit `storage_root` threading ([7a7e7e0](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/7a7e7e0))

### SQLite Disaster Recovery

- Salvage-based disaster recovery with archive reconstruction and merge ([dcd2a47](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/dcd2a47))
- Reconstruct file reservations from archive storage ([70dc440](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/70dc440))
- Eliminate per-connection `journal_mode WAL` contention; harden write-retry logic ([fbb4baf](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/fbb4baf))
- MVCC retry extraction, BusySnapshot recognized as MVCC conflict ([5a5f715](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/5a5f715), [1b1e029](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/1b1e029))

### Installer Hardening

- Legacy launcher takeover shims, i64 DB adoption, env parsing hardening ([dfbefe7](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/dfbefe7))
- Detect aliases in sourced files (ACFS) and kill all Python processes during upgrade ([80137e9](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/80137e9))
- Repair same-version installs when `am` is still shadowed by Python ([9215e86](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/9215e86))
- Harden PATH management for login shells and non-interactive zsh ([a60a46c](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/a60a46c))

### Cross-Project Isolation

- Cross-project message isolation, multi-addr health check, batch tracking ([ec7a7c4](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/ec7a7c4))
- Server-first dispatch for `send`, `reply`, and `inbox` commands ([652c245](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/652c245))
- Sender vs agent filtering distinction for outbox queries ([60b741f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/60b741f))

### Operations and Monitoring

- Database lock probe and startup pipeline hardening ([27e46f0](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/27e46f0))
- Release bundle validation, graceful TUI signal termination ([00909be](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/00909be))
- Coalescer depth counter underflow fix with saturating CAS decrement ([eb413ac](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/eb413ac))
- IPv4/IPv6 wildcard normalization for client connections ([019f1b6](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/019f1b6))
- TUI palette caching, contrast tuning, rendering optimizations ([7359497](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/7359497))
- Archive-snapshot robot fallback, inbox resilience ([331e920](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/331e920))

---

## [v0.2.3](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.3) — 2026-03-11 **[Release]**

93 commits since v0.2.2 | [Compare](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.2.2...v0.2.3)

Large feature release with DbConnGuard RAII wrapper, doctor subcommand enhancements, TOML config support, BCC messaging, and extensive query/storage improvements. Also enables Windows builds by removing the optional kafka dependency.

### Database Layer

- `DbConnGuard` RAII wrapper for explicit SQLite connection cleanup ([14867d3](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/14867d3))
- All short-lived pool/search connections wrapped in `DbConnGuard` ([228891d](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/228891d))
- `release_reservations_by_ids_returning_ids` and search cache authorization keying ([a0b1742](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/a0b1742))
- Centralized clock-skew-aware timestamps module ([c51dc23](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/c51dc23), [000c29e](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/000c29e))
- Batch thread participant lookup and unified inbox pagination fix ([5bae811](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/5bae811))
- Denormalize `recipients_json` on message insert ([45052f1](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/45052f1))
- Correct `sqlite://` URI path parsing to preserve absolute paths ([ba01bb5](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/ba01bb5))
- Race condition fix in `now_micros()` monotonic clock ([4a71727](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/4a71727))

### CLI and Doctor Enhancements

- Foreign key integrity checks and orphaned recipient cleanup ([d69bbf7](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/d69bbf7))
- `sqlite3 quick_check` rescue and new integration tests ([4502029](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/4502029))
- SQLite health probes, doctor orphan detection, MCP config URL repair ([890e40d](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/890e40d))
- Recognize `-cli` binary names and fall back to listener PIDs for alias-launched servers ([65e7e62](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/65e7e62))
- Harden service install and tighten port-kill safety ([df11d13](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/df11d13))

### Configuration and Tooling

- TOML config support, HTTP URL mode detection, pool-scoped caching, provider prefix stripping ([dd71439](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/dd71439))
- Tool-aware MCP config rewriting, SQLite lock retry, snapshot hardening ([08876b7](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/08876b7))
- Codex integration switched from stale JSON/HTTP to TOML/stdio config ([ca6e0dc](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/ca6e0dc))
- ATC engine configuration via 10 environment variables ([f70c0f6](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/f70c0f6))

### Messaging and Agent Resolution

- Agent name normalization to PascalCase across all entry points ([0d3136e](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/0d3136e), [84a938e](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/84a938e), [be8fcce](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/be8fcce))
- LLM integration hardening: Anthropic auth, JSON extraction, char boundary safety ([758604c](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/758604c))
- BCC redaction in inbox copies, proper BCC archival ([f46de2f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/f46de2f))
- Strict validation for limits, repo paths, and ordered-prefix parsing ([595af1d](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/595af1d))
- `send_message` alias normalization and stricter unique constraint detection ([af0b0e6](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/af0b0e6))
- Numeric thread reference resolution for root messages ([3abbe85](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/3abbe85))

### Server Architecture

- Async supervisor architecture, SQL query caching, MVCC async backoff ([038e53c](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/038e53c))
- Robust HTTP supervisor lifecycle with timeout-escalated shutdown, watchdog thread, and retry respawn loop ([43f6a11](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/43f6a11))
- Per-recipient read tracking, importance filter propagation, live mark-read in mail UI ([f5530ba](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/f5530ba))
- Reservation enrichment with project and `created_ts` fields ([0c4df4c](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/0c4df4c))

### Other Highlights

- Removed optional kafka feature from asupersync dependency, enabling Windows builds ([a813517](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/a81351741a39b876156b45103f07ca55ec3cb5b7))
- Sender_id wired through search pipeline and result models ([cd9c5d6](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/cd9c5d6), [0c75080](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/0c75080))
- TOON encoder deadlock prevention, reservation race fix ([9533b47](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/9533b47))
- Fail-closed activity probes and precise stale release reporting ([af0b0e6](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/af0b0e6))
- Navigation views for robot: urgent, ack, tooling, identity, config ([de53a3a](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/de53a3a))

---

## v0.2.2 — 2026-03-07 **[Tag only]**

84 commits since v0.2.1 | [Compare](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.2.1...v0.2.2)

Massive stabilization release. Unifies case-insensitive agent resolution across the entire stack, adds durability probes, introduces TUI V3 screens with batch operations, and applies deep query/storage hardening.

### Case-Insensitive Agent Resolution

Unified case-insensitive agent name matching across DB, CLI, server, tools, and resources, preventing duplicate agent registrations from case mismatches:

- Comprehensive cross-crate resolution ([baa350f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/baa350f), [516a089](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/516a089), [f5ab55e](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/f5ab55e))
- Robot deduplication for case-insensitive name collisions ([7fee0ee](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/7fee0ee))

### TUI Improvements

- Shared tick event batching, interior mutability, layout artifact prevention ([adad36c](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/adad36c))
- JSON tree detail view, search filter presets, contrast guard cadence ([898510f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/898510f))
- JSON tree clipboard copy support and contextual copy actions ([67eeec0](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/67eeec0))
- Dashboard hotspot remediation with thread-local caches and constant precomputation ([75e511b](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/75e511b))
- Dirty-state gated data ingestion on all TUI screens ([b9bff58](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/b9bff58))
- TUI spin watchdog, sqlite auto-recovery, and highlight fix ([eff669d](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/eff669d))
- Lazy screen materialization, semantic db-stats diffing ([f0a09af](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/f0a09af))
- Deferred background worker startup and ambient renderer cached-composite optimization ([95c4ba9](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/95c4ba9))

### Database and Storage

- Durability probes, pool improvements, hardened agent/message operations ([fa9b3e9](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/fa9b3e9))
- Enhanced search v3, integrity metrics, query pagination, JSONL reconstruction ([eb7b21b](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/eb7b21b))
- Schema migrations through canonical SQLite to prevent index corruption ([c630e7f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/c630e7f))
- SQL injection fix, WAL compatibility, agent dedup, metric safety ([3eab38d](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/3eab38d))
- Post-migration integrity guard and strengthened quarantine test ([cbc574c](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/cbc574c))
- Robust coalescer commit pipeline with structured outcomes and failure tracking ([146e54f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/146e54f))

### Installer and CLI

- SHA256 checksum verification in `install.ps1` and E2E test hardening ([8006931](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/8006931))
- `--no-tui` flag, `--rollback` migration, expanded doctor checks, startup refactor ([8449aee](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/8449aee))
- Service management CLI, pane identity tools, TUI scroll fixes ([7c374ff](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/7c374ff))
- Eliminate stale WAL/SHM sidecar propagation during DB copy ([1ea8604](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/1ea8604))
- Kafka transport enablement via `crossterm-compat` features ([cfcaa05](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/cfcaa05))

### Server

- Health signature headers, PID-aware port clearing ([9a08dad](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/9a08dad))
- Attachment processing, thread ID validation, guard environment tests ([3496194](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/3496194))
- Responsive breakpoint layouts and side detail panels on all screens ([6b4f66a](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/6b4f66a))
- HTTP liveness probe supervisor and hardened listener config ([3db82b1](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/3db82b1))
- Tailscale remote-access detection and display ([c602abb](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/c602abb))

### Performance

- `DbWarmupState` enum for three-state DB readiness tracking ([3d2e326](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/3d2e326))
- Dashboard render coalescing and lazy export snapshot refresh ([c613e9e](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/c613e9e))
- Resize coalescing, diff strategy, and contrast guard optimizations ([a167585](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/a167585))

---

## [v0.2.1](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.1) — 2026-03-03 **[Release]**

27 commits since v0.2.0 | [Compare](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.2.0...v0.2.1)

Focused on `am doctor fix`, TUI V2 testing, installer UX, and performance improvements.

### am doctor fix

- Automatic remediation for 6 fixable checks via `am doctor fix` subcommand ([e9a7dbe](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/e9a7dbe0e5bfa08be518419a6080af9d8f5deea3))
- Bug fixes, robustness hardening, and performance improvements across core/db/server/tools ([acd475f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/acd475f))

### Installer

- `--dry-run` preview mode and piped install confirmation ([7e2f875](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/7e2f875))
- Incident regression gates, robust alias displacement, E2E test hardening ([29e48dd](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/29e48dd))

### TUI

- Batch `mark_unread` + 21 batch selection tests ([53a5051](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/53a5051))
- 31 V2 TUI tests across 4 modules ([30c9d43](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/30c9d43))
- Theme snapshot tests with 16ms budget enforcement ([81adf8f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/81adf8f))
- Eliminate double housekeeping tick, persist contrast-guard cache, fix search hot-loop ([18489a5](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/18489a5))
- Reservation expiry-driven refresh ([7777e6d](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/7777e6d))

### Performance

- Static `LazyLock` regexes, `getrandom` for agent names, coalescer `worker_count` ([c821a4f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/c821a4f))
- Persistent caches for cleanup prober, embedding queue drain, retry scheduling ([5eba4d5](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/5eba4d5))

### Testing

- Truth oracle, incident capture, and migration test infrastructure ([9981998](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/9981998))
- Screen diagnostics, truth assertions, auth improvements ([afd43bd](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/afd43bd))
- Scope-aware caching, FrankenSQLite compat, and correctness fixes ([bc1c340](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/bc1c340))

### Security

- Replace exposed bearer token in `factory.mcp.json` ([18d50e0](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/18d50e0))

---

## [v0.2.0](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.2.0) — 2026-03-02 **[Release]**

325 commits since v0.1.0 | [Compare](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/v0.1.0...v0.2.0)

Massive release touching every subsystem. Introduces Search V3 (two-tier Tantivy + lexical bridge architecture), the 15-screen TUI operations console, a human-readable web dashboard, write-behind queue for extreme load resilience, RBAC/JWT enforcement, console split-mode with command palette, and comprehensive E2E/conformance testing.

### Search V3 Architecture

Complete search rewrite from SQL-based FTS5 to a two-tier Tantivy + lexical bridge architecture:

- Decomposed monolithic search into focused modules with two-tier architecture ([43ec691](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/43ec691))
- Incremental Tantivy backfill with watermark-based skip ([bf7a6c2](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/bf7a6c2))
- Scope-aware cache discriminator to prevent cross-scope query collisions ([d376b82](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/d376b82))
- CLI and robot search routed through Search V3 service ([c758017](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/c758017))
- All TUI screens migrated from SQL planner to unified search service ([c94f5cd](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/c94f5cd))
- Removed SQL LIKE fallback entirely ([9429825](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/9429825))
- Two-tier search observability metrics and quality health reporting ([72f7328](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/72f7328), [8962bbf](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/8962bbf))

### TUI Operations Console

Full-screen interactive TUI with multi-screen operations cockpit:

- 15-screen TUI: dashboard, messages, threads, agents, contacts, reservations, search, timeline, metrics, health, analytics, attachments, archive browser, and more ([7278617](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/7278617), [10083df](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/10083df))
- Server-side compose dispatch via sync SQLite ([3c3e135](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/3c3e135))
- Compose panel with validated send dispatch ([caf494e](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/caf494e), [43c2bec](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/43c2bec))
- Mouse drag-and-drop message rethreading across screens ([b04ff78](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/b04ff78))
- Vim-style visual multi-selection with batch actions ([5e1209c](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/5e1209c))
- Interactive widget inspector overlay for debugging ([76afea9](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/76afea9))
- Theme integration mapping ftui palettes to TUI styles ([e22c250](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/e22c250))

### Console Split-Mode

- Alt-screen split layout wired into server ([dbf52f1](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/dbf52f1))
- Command palette with 25 actions and dispatch wiring ([d601d55](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/d601d55))
- ConsoleCaps detection, banner, help overlay, OSC-8 hyperlink support ([1eda13e](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/1eda13e), [47b6fcc](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/47b6fcc))
- Event timestamps, kind filter, and detail enhancements ([6b364da](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/6b364da))

### Web Dashboard

- Human-readable UI dashboard with archive browser and mail views ([342b821](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/342b821))
- RBAC/JWT enforcement, tool instrumentation, mail UI pagination ([86dd07d](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/86dd07d))
- Retention engine, health endpoints, tool metrics, mail UI module ([2eb5a8f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/2eb5a8f))

### Database and Storage

- v13 poller indexes, `busy_timeout` pragma, lock-retry migration engine ([8322891](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/8322891))
- v3 migration for TEXT timestamps ([50977c6](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/50977c6))
- Write-behind queue for extreme load resilience ([da5e317](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/da5e317))
- Async commit coalescer for storage pipeline ([da5e317](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/da5e317))
- Expand query layer with retention, tracking, schema improvements ([c281fd5](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/c281fd5))
- Retry layer, expanded error taxonomy, hardened connection pool ([a8d8101](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/a8d8101))
- Three-way JOIN replaced with two-phase sampling in consistency probe ([df6e0c7](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/df6e0c7))
- Drop legacy Python FTS triggers on migration to prevent constraint failures ([880a0a9](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/880a0a9))
- S3-FIFO frequency count preservation on main queue promotion ([3d393dc](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/3d393dc))

### Performance

- Deferred backfill, integrity cache, persistent poller connections ([24b5636](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/24b5636))
- Startup latency optimization with redundant probe skip and minimal pool allocation ([27cd3fe](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/27cd3fe))
- Suppress noisy fsqlite tracing, minimize worker pool allocations ([44ecfc3](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/44ecfc3))
- Two-tier search index optimized with direct chunk iteration and destructuring moves ([09c2d6d](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/09c2d6d))

### Security

- TOCTOU race fix in env file creation ([bba526a](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/bba526a))
- Enforce 0600 permissions on env files containing bearer tokens ([2acd47d](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/2acd47d))
- Path traversal prevention in agent detection module ([a827c2e](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/a827c2e))

### Installer

- Uninstall mode, MCP config management, Windows installer ([77b4215](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/77b4215))
- Setup self-heal fingerprint cache and preflight optimization ([3d9c9f0](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/3d9c9f0))
- Fresh install surface validation suite ([84bc664](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/84bc664))

### CLI and Tools

- ~15 CLI commands implemented, replacing `NotImplemented` stubs ([935b183](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/935b183))
- CLI overhaul with rich output and expanded conformance test runner ([9953f94](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/9953f94))
- Major CLI expansion with output module, new commands, and 123+ tests ([440d358](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/440d358))
- Guard rewrite with rename and ignorecase support ([c4c742a](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/c4c742a))
- Glob-to-regex rewrite with `[]`, `{}` syntax support ([894ebb1](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/894ebb1))
- LLM stub mode, identity resource, tool metrics reset ([a748623](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/a748623))
- TOON output format with comprehensive tests ([285036b](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/285036b), [bc0ec45](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/bc0ec45))
- am runner + MCP base-path alias ([33ab58a](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/33ab58a))
- Pre-TUI startup banner, reservation validation, port migration to 8899 ([ef15f00](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/ef15f00))

### Share/Export Pipeline

- Self-contained HTML viewer and improved bundle finalization ([eab8cb2](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/eab8cb2))
- Deterministic ZIP output, stricter crypto validation ([852fa13](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/852fa13))
- Chunked export params and share pipeline benchmarks ([73d814a](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/73d814a))

### Testing

- 54 input validation + serde tests for tool modules ([6d57e63](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/6d57e63))
- E2E share/export test suite and CLI integration tests ([1c333b2](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/1c333b2))
- CLI stability test suite, stdio transport verification ([16df695](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/16df695), [099780f](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/099780f))
- Addressed GitHub issues #8-#18 across multiple subsystems ([d3ec890](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/d3ec890))

---

## [v0.1.0](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/releases/tag/v0.1.0) — 2026-02-24 **[Release -- Initial]**

802 commits | [Compare](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/compare/213eac7750fa368ca2b39fa72e455034158023ff...v0.1.0)

Initial public release of the Rust port of [mcp_agent_mail](https://github.com/Dicklesworthstone/mcp_agent_mail). Full feature parity with the Python reference implementation plus substantial performance improvements. Development began on 2026-02-05 with the [initial commit](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/213eac7750fa368ca2b39fa72e455034158023ff).

### MCP Server

- **34 MCP tools** across 9 clusters: messaging, reservations, search, macros, build slots, identity, resources, contacts, and products
- **23+ MCP resources** with conformance-tested JSON output
- **Dual-mode interface**: MCP server (`mcp-agent-mail` binary, stdio/HTTP transport) and operator CLI (`am` binary) share the same tool implementations but enforce strict surface separation
- Tool filtering profiles and config-aware builder ([040298e](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/040298e))

### Storage Layer

- **Git-backed archive** for human-auditable message history, reservations, and agent profiles ([c05bb3b](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/c05bb3b), [7ba9fe6](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/7ba9fe6))
- Attachment pipeline with automatic WebP conversion ([eb5bb09](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/eb5bb09))
- Advisory file locks and commit queue batching ([ec3bd47](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/ec3bd47))
- **SQLite** with WAL, connection pooling, FTS5 full-text search
- Write-behind cache with async commit coalescer

### Coordination

- **Advisory file reservations**: exclusive or shared leases on file globs with TTL
- **Pre-commit guard** for file reservation enforcement with conflict detection ([09aa77e](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/09aa77e))
- Force-release with multi-signal heuristics ([f1ccdce](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/f1ccdce))
- Query tracking and instrumentation module ([6526d80](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/6526d80))

### Share/Export Pipeline

- Full share/export pipeline with snapshot, scope, scrub, finalize, bundle, and optional encryption ([be68db2](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/be68db2))
- Deterministic ZIP output with crypto validation

### CLI

- Interactive console with split-mode layout
- ~15 operator commands for server management, diagnostics, and agent operations
- TOON output format with deterministic stub encoders ([285036b](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/285036b))

### Testing and Quality

- Conformance test suite against Python reference fixtures ([801c340](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/801c340))
- E2E test harness with guard test suite ([c4471d8](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/c4471d8))
- Benchmarks with baseline budgets and golden outputs ([891c47c](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/891c47c))

### Distribution

- Multi-platform binaries: Linux x86_64, macOS arm64, Windows x86_64 ([1c569d7](https://github.com/Dicklesworthstone/mcp_agent_mail_rust/commit/1c569d7b1a3f51e48c0f0d4fe97a8846a118c7a3))
- curl-bash installer with platform auto-detection and Codex CLI auto-configuration
- `mcp-agent-mail` (MCP server) and `am` (operator CLI) shipped as separate binaries
