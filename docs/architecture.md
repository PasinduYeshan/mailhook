# Architecture

Single Rust process, three TCP listeners on a Tokio runtime, in-memory ring
buffers, optional mock-rule engine.

## Process layout

```
mailhook (one process)
  ├─ SMTP listener        :7725   smtp::handle → Store::add_mail
  ├─ Hook listener        :7790   hyper handler → Store::add_hook
  │                                          ↘ match_rule → custom response
  └─ Query API + Web UI   :7791   hyper handler
                                  ├─ /mail, /hook, /rule  (REST)
                                  ├─ /tail               (NDJSON stream)
                                  └─ /, /ui              (embedded HTML)
```

`server::run` binds all three listeners first (a busy port fails fast), then
spawns one accept loop per listener. All share one `Arc<Store>` (in-process —
no IPC, no DB).

## Storage

In-memory ring buffers:

- `mails: VecDeque<Arc<Mail>>` — capped at `--cap` (default 500)
- `hooks: VecDeque<Arc<Hook>>` — capped at `--cap`
- `rules: Vec<Rule>` — uncapped (user-managed)
- a `tokio::sync::broadcast` channel (64 events) for live-tail subscribers

One `std::sync::RwLock` protects the buffers. Captures are stored as `Arc`,
so listing takes the read lock only long enough to clone pointers; JSON is
written outside the lock, streamed to the client in 64 KiB chunks. Tail events
are serialized once per capture, and only when someone is subscribed; a slow
subscriber skips events instead of stalling the producer.

Restarting the daemon wipes the buffer. Nothing is persisted to disk.

## Daemon control

`mailhook start` self-spawns `mailhook serve` detached:

1. Resolve own executable path via `std::env::current_exe`.
2. Spawn `exe serve …` and call `setsid()` in the child before exec (new
   session → immune to parent shell exit).
3. Redirect stdout/stderr to `~/.local/var/mailhook/log/mailhook.log`.
4. Write child pid to `~/.local/var/mailhook/run/mailhook.pid`.
5. Wait until `serve` writes `run/mailhook.json` (its bound ports), or
   report the log if the child exits first (e.g. a busy port).

`stop` only signals the pid in the pidfile (or `mailhook.json`), and only
after `ps` confirms it is still a `mailhook serve` process, so a stale pid
reused by another program is never killed. It sends `SIGTERM`, waits up to
5 s for exit, then `SIGKILL`s. Other `mailhook serve` processes (other state
dirs, hand-run `serve`) are listed but left alone unless `stop --all`.

## Resource footprint

Measured on macOS arm64 (see [`rust-rewrite.md`](rust-rewrite.md) for the
full benchmark against the Go version):

| Metric | Value |
| ------ | ----- |
| Binary | ~2.5 MB (stripped, LTO) |
| RSS idle | ~3.5 MB |
| RSS holding 500 mails + 500 hooks after load | ~21 MB |
| CPU idle | ~0% |
| FDs    | 3 listeners + per-connection |

## Repo layout

```
mailhook/
├── README.md               install + quick start
├── Cargo.toml              crate manifest (release profile: LTO, strip)
├── Makefile                build / install / test / bench / snapshot
├── .goreleaser.yaml        release archives + Homebrew cask
├── src/
│   ├── main.rs             entry point, subcommand dispatch, usage
│   ├── cli.rs              mail / hook / rule / tail / serve commands
│   ├── client.rs           blocking HTTP/1.1 client for the CLI
│   ├── daemon.rs           start / stop / restart / status / logs
│   ├── flags.rs            Go-style flag parsing (-x v, --x=v)
│   ├── model.rs            Mail / Hook / Rule / Link / SMS wire types
│   ├── timefmt.rs          RFC 3339 formatting, local time for the CLI
│   └── server/
│       ├── mod.rs          run(): binds and spawns the three listeners
│       ├── store.rs        ring buffers, rules, ids, event bus
│       ├── smtp.rs         SMTP sink
│       ├── mime.rs         MIME parsing: multipart, QP/base64, RFC 2047, charsets
│       ├── extract.rs      links, one-time codes, SMS fields
│       ├── web.rs          webhook receiver, Query API, embedded UI
│       └── ui.html         Web UI (embedded with include_str!)
├── bench/                  Go vs Rust load generator, parity check, results
├── scripts/install.sh      release installer
├── docs/                   cli, api, rules, integration, architecture, rust-rewrite
└── SKILL.md                agent-facing skill manifest
```

About 3,900 lines of Rust, unit tests for parsing and extraction included. Web UI:
~1,300 lines of self-contained HTML/CSS/JS (no framework, no build step).

The UI renders HTML mail in an iframe with `sandbox="allow-same-origin
allow-popups allow-popups-to-escape-sandbox"`: no script runs, links open
in a new tab, and the parent can size the frame to its content. `cid:`
images are rewritten to `/mail/{id}/part/{n}`, which is served with
`Content-Security-Policy: sandbox` so an attachment can never run script
on the API origin.

## Module graph

```
main → cli    → server, client, daemon
     → daemon → server (Config, defaults only)
cli, client, server → model
```

- `main` dispatches subcommands; only `serve` starts a Tokio runtime, the
  inspection commands are plain blocking code.
- `cli` holds the user-facing commands; `client` is a ~150-line HTTP/1.1
  client (Content-Length and chunked) so the CLI needs no HTTP library.
- `daemon` is process-level glue: spawn / kill / inspect, through the binary
  path, pidfile and runtime file.

## Dependencies

Kept small and mainstream: `tokio` and `hyper` for networking, `serde` /
`serde_json` for the API, `regex` for extraction, `html-escape` for entity
decoding, `libc` for `setsid`, `kill` and local time. MIME, base64,
quoted-printable, RFC 2047/2231 and charset handling are written in-crate.
The web UI is embedded at compile time with `include_str!`; there is no
filesystem dependency at runtime.

## Threading model

- A multi-threaded Tokio runtime (one worker per core); each accepted
  connection is a lightweight task, not a thread.
- Handlers are short-lived; extraction runs inline on the worker.
- `/tail` holds one task per live subscriber for the duration of the
  streaming connection.
- SMTP sessions time out after 5 minutes; HTTP headers must arrive within
  10 seconds.

No worker pools, no rate limits, no admission control. This is fine for
local testing; do not put mailhook on a network you don't trust.
