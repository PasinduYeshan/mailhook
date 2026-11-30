#!/usr/bin/env python3
"""Benchmark Go vs Rust mailhook: startup, throughput, latency, CPU and memory.

usage: bench.py GO_BINARY RUST_BINARY LOADGEN_BINARY [ROUNDS]
Each round starts a fresh server per implementation (alternating, so
thermal or background noise hits both), runs the same phases, and the
median across rounds is reported. Prints a Markdown table and writes
bench/results.json.
"""
import json, os, re, signal, statistics, subprocess, sys, tempfile, time, urllib.request

GO, RS, LOADGEN = sys.argv[1:4]
ROUNDS = int(sys.argv[4]) if len(sys.argv) > 4 else 3
HERE = os.path.dirname(os.path.abspath(__file__))

PHASES = [  # name, loadgen args (port offset, mode, extra)
    ("hook", 1, ["-mode", "hook", "-c", "32", "-n", "50000"]),
    ("smtp", 0, ["-mode", "smtp", "-c", "16", "-n", "10000"]),
    ("list_mail", 2, ["-mode", "get", "-path", "/mail", "-c", "8", "-n", "1000"]),
    ("list_hook", 2, ["-mode", "get", "-path", "/hook", "-c", "8", "-n", "2000"]),
]


def rss_kb(pid):
    out = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
    return int(out) if out else 0


def cpu_s(pid):
    out = subprocess.run(["ps", "-o", "cputime=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
    parts = [float(x) for x in out.split(":")]
    s = 0.0
    for x in parts:
        s = s * 60 + x
    return s


def healthy(port):
    try:
        with urllib.request.urlopen(f"http://127.0.0.1:{port}/healthz", timeout=1) as r:
            return r.status == 200
    except OSError:
        return False


def start(binary, base):
    env = dict(os.environ, MAILHOOK_DIR=tempfile.mkdtemp())
    t0 = time.perf_counter()
    p = subprocess.Popen([binary, "serve", "--smtp", str(base), "--hook", str(base + 1), "--api", str(base + 2)],
                         env=env, stderr=subprocess.DEVNULL)
    while not healthy(base + 2):
        if p.poll() is not None:
            sys.exit(f"{binary} exited on startup")
        time.sleep(0.002)
    return p, time.perf_counter() - t0


def startup_ms(binary, base, n=15):
    times = []
    for _ in range(n):
        p, t = start(binary, base)
        times.append(t * 1000)
        p.send_signal(signal.SIGTERM)
        p.wait()
    return statistics.median(times)


def one_round(binary, base):
    r = {}
    p, _ = start(binary, base)
    peak = 0
    try:
        time.sleep(1)
        r["rss_idle_mb"] = rss_kb(p.pid) / 1024
        for name, off, args in PHASES:
            c0 = cpu_s(p.pid)
            lg = subprocess.Popen([LOADGEN, "-addr", f"127.0.0.1:{base + off}", *args], stdout=subprocess.PIPE, text=True)
            while lg.poll() is None:  # sample RSS while the load runs
                peak = max(peak, rss_kb(p.pid))
                time.sleep(0.05)
            res = json.loads(lg.stdout.read())
            if res["errors"]:
                print(f"warning: {binary} {name}: {res['errors']} errors", file=sys.stderr)
            res["cpu_s"] = cpu_s(p.pid) - c0
            res["cpu_ms_per_1k_ops"] = res["cpu_s"] / res["ops"] * 1e6
            r[name] = res
        r["rss_peak_mb"] = max(peak, rss_kb(p.pid)) / 1024
        r["rss_full_mb"] = rss_kb(p.pid) / 1024  # 500 mails + 500 hooks held
        time.sleep(5)
        r["rss_full_after_5s_mb"] = rss_kb(p.pid) / 1024
    finally:
        p.send_signal(signal.SIGTERM)
        p.wait()
    return r


def median_of(rounds):
    def merge(vals):
        if isinstance(vals[0], dict):
            return {k: merge([v[k] for v in vals]) for k in vals[0]}
        if isinstance(vals[0], (int, float)) and not isinstance(vals[0], bool):
            return statistics.median(vals)
        return vals[0]
    return merge(rounds)


def main():
    impls = {"go": (GO, 27725), "rust": (RS, 28725)}
    rounds = {k: [] for k in impls}
    for i in range(ROUNDS):
        for k, (b, base) in impls.items():
            print(f"round {i + 1}/{ROUNDS}: {k}", file=sys.stderr)
            rounds[k].append(one_round(b, base))
    res = {k: median_of(v) for k, v in rounds.items()}
    for k, (b, base) in impls.items():
        res[k]["startup_ms"] = startup_ms(b, base)
        res[k]["binary_mb"] = os.path.getsize(b) / 1e6
    res["machine"] = {
        "cpu": subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True, text=True).stdout.strip(),
        "cores": os.cpu_count(),
        "os": subprocess.run(["sw_vers", "-productVersion"], capture_output=True, text=True).stdout.strip(),
        "go": subprocess.run(["go", "version"], capture_output=True, text=True).stdout.strip(),
        "rustc": subprocess.run(["rustc", "--version"], capture_output=True, text=True).stdout.strip(),
        "rounds": ROUNDS,
    }
    with open(os.path.join(HERE, "results.json"), "w") as f:
        json.dump({**res, "raw_rounds": rounds}, f, indent=2)

    g, r = res["go"], res["rust"]

    def row(label, gv, rv, unit, lower_better=True, fmt="{:.1f}"):
        ratio = gv / rv if lower_better else rv / gv
        print(f"| {label} | {fmt.format(gv)} {unit} | {fmt.format(rv)} {unit} | {ratio:.2f}× |")

    print("| Metric | Go | Rust | Rust advantage |\n|---|---|---|---|")
    row("Binary size", g["binary_mb"], r["binary_mb"], "MB")
    row("Startup to first healthy request", g["startup_ms"], r["startup_ms"], "ms")
    row("RSS idle", g["rss_idle_mb"], r["rss_idle_mb"], "MB")
    row("RSS peak under load", g["rss_peak_mb"], r["rss_peak_mb"], "MB")
    row("RSS holding 500 mails + 500 hooks", g["rss_full_mb"], r["rss_full_mb"], "MB")
    row("…same, 5 s later", g["rss_full_after_5s_mb"], r["rss_full_after_5s_mb"], "MB")
    for name, _, _ in PHASES:
        row(f"{name} throughput", g[name]["ops_per_sec"], r[name]["ops_per_sec"], "ops/s", lower_better=False, fmt="{:,.0f}")
        row(f"{name} p50 latency", g[name]["p50_ms"], r[name]["p50_ms"], "ms", fmt="{:.2f}")
        row(f"{name} p99 latency", g[name]["p99_ms"], r[name]["p99_ms"], "ms", fmt="{:.2f}")
        row(f"{name} server CPU per 1k ops", g[name]["cpu_ms_per_1k_ops"], r[name]["cpu_ms_per_1k_ops"], "ms")


main()
