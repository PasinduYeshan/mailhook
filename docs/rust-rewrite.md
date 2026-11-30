# Rust rewrite: results

The [`rust/`](../rust) folder holds a full port of mailhook to Rust: SMTP
catcher, webhook receiver, mock rules, Query API, live tail, web UI, CLI and
background daemon. It is a drop-in replacement: same flags, same ports, same
JSON, and the same `ui.html` (embedded from `internal/server/`). The Go version
is untouched, so both can be built and compared side by side.

```bash
make rust                  # builds rust/target/release/mailhook
make bench                 # parity check + benchmark, Go vs Rust
```

## Results

Apple M1 Pro (8 cores), macOS 26.6, Go 1.27.4, rustc 1.100.1. Median of 3
alternating rounds, each against a freshly started server holding up to 500
mails and 500 hooks (the default `--cap`). The load generator
([`bench/loadgen`](../bench/loadgen/main.go)) is the same binary for both and
runs on the same machine.

| Metric | Go | Rust | Rust advantage |
|---|---|---|---|
| Binary size | 7.5 MB | 2.4 MB | 3.1× smaller |
| Startup to first healthy request | 8.8 ms | 5.4 ms | 1.6× faster |
| RSS idle | 13.2 MB | 3.6 MB | 3.7× less |
| RSS peak under load (= RSS holding 500 mails + 500 hooks afterwards) | 84.4 MB | 20.7 MB | 4.1× less |
| Webhook throughput (32 clients, 50k POSTs) | 22,734 req/s | 71,154 req/s | 3.1× |
| Webhook latency p50 / p99 | 1.00 / 5.79 ms | 0.38 / 1.50 ms | 2.6× / 3.9× |
| Webhook server CPU per 1k requests | 179 ms | 40 ms | 4.5× less |
| SMTP throughput (16 sessions, 10k multipart mails) | 18,373 mail/s | 25,404 mail/s | 1.4× |
| SMTP latency p50 / p99 | 0.80 / 1.76 ms | 0.60 / 1.21 ms | 1.3× / 1.5× |
| SMTP server CPU per 1k mails | 201 ms | 107 ms | 1.9× less |
| `GET /mail` with 500 mails (8 clients) | 1,896 req/s | 3,088 req/s | 1.6× |
| `GET /mail` latency p50 / p99 | 3.46 / 11.62 ms | 2.10 / 7.86 ms | 1.6× / 1.5× |
| `GET /hook` with 500 hooks (8 clients) | 4,126 req/s | 7,214 req/s | 1.7× |
| `GET /hook` latency p50 / p99 | 1.62 / 5.30 ms | 0.94 / 2.70 ms | 1.7× / 2.0× |

With a live `/tail?ops=1` subscriber attached (what the web UI keeps open),
webhook throughput was about 18k req/s for Go and 64k req/s for Rust, at
roughly 180 vs 42 ms of server CPU per 1k requests.

Raw numbers for every round are in [`bench/results.json`](../bench/results.json).

## What made the difference

- **Idle memory and binary size**: no garbage-collected runtime. Tokio and
  hyper cost a few MB; the Go runtime alone is ~10 MB resident.
- **Memory under load**: Go's GC keeps a heap of roughly twice the live data
  and returns it slowly; it stayed at 84 MB five seconds after the load
  ended. The first Rust build sat at 53 MB, because each `GET /mail` built its
  1.3 MB response in one growing buffer. Streaming lists in 64 KiB chunks
  brought that to 21 MB and also fixed the p99 tail (it had been 18 ms, worse
  than Go). mimalloc was tried and used more memory (30 MB), so the system
  allocator stays.
- **Webhook CPU**: hyper's HTTP/1 path is leaner than `net/http`, extraction
  regexes are compiled once into a DFA-based engine, and capture records are
  shared as `Arc` instead of copied. Live-tail events are serialized only
  when someone is subscribed (Go always marshals them); the measurement above
  with a subscriber attached shows this accounts for a small part of the gap.
- **SMTP**: the smallest gain, because each mail is dominated by MIME parsing
  and regex work that both versions do in a similar way.

## Behaviour differences

Checked with [`bench/parity.py`](../bench/parity.py), which sends the same
mails (multipart, Latin-1 quoted-printable, RFC 2047 headers, inline images,
attachments, headerless text) and webhooks (JSON, form, XML, query-only,
mocked by a rule) to both servers and diffs every API response: identical
apart from ids and timestamps. The UI, CLI and daemon commands were also run
against the Rust server, and the Rust CLI against a Go daemon.

Known, intentional differences:

- Capture ids never collide: the Rust store bumps the nanosecond id when two
  captures land in the same tick (Go can repeat an id under load).
- JSON output does not escape `<`, `>` and `&` as `<…`; Go's encoder
  does. Parsed values are identical, and `GET /mail` is ~17% smaller.
- Lists (`GET /mail`, `GET /hook`) are sent chunked instead of with a
  `Content-Length`.
- A malformed quoted-printable body is decoded leniently instead of being
  shown raw.
- Multipart nesting is followed 32 levels deep at most.
- Paths such as `/a//b` reach the webhook handler as sent; Go's mux
  redirects them to the cleaned path first.

## Layout

| File | Role |
|---|---|
| `rust/src/main.rs` | subcommand dispatch, usage |
| `rust/src/server/{mod,store,smtp,web}.rs` | listeners, ring buffers, SMTP, HTTP (hyper) |
| `rust/src/server/mime.rs` | headers, multipart, QP/base64, RFC 2047/2231, charsets |
| `rust/src/server/extract.rs` | codes, links, SMS detection (ports of the Go tests included) |
| `rust/src/{cli,client,flags,daemon}.rs` | CLI, tiny HTTP client, Go-style flags, start/stop/status |
| `rust/src/timefmt.rs` | RFC 3339 in Go's format, local time for the CLI |
| `bench/` | load generator, parity check, benchmark driver, results |
