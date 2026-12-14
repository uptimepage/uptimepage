# Load test

End-to-end harness. Spawns workers driving the production check executor against in-process mock servers. Different from the [micro-benchmarks](benchmarks.md), which measure single-call cost via Criterion.

```bash
cargo run --release --bin loadtest
```

## Linux verification (Docker)

50k concurrent runs need Linux kernel knobs that macOS doesn't expose. The compose stack ships a `loadtest` profile that runs the binary inside a Linux container with the required sysctls and ulimits:

```bash
docker compose --profile loadtest build loadtest
docker compose --profile loadtest run --rm loadtest

# override on the fly
docker compose --profile loadtest run --rm \
  -e CONCURRENCY=100000 -e DURATION_SECS=60 loadtest
```

The profile's 50,000 workers are a stress setting. Every check opens a fresh connection, so on a laptop expect connect timeouts at that level; lower `CONCURRENCY` when you want a clean comparison between two builds.

The container sets `net.core.somaxconn=8192`, `net.ipv4.tcp_tw_reuse=1`, `net.ipv4.ip_local_port_range=10000 65535`, and `nofile=1048576` — none require `--privileged` since these sysctls are namespaced.

## Env

| Env | Default | Purpose |
|---|---|---|
| `CONCURRENCY` | `50000` | concurrent virtual workers |
| `DURATION_SECS` | `30` | how long to drive load |
| `TIMEOUT_MS` | `5000` | per-check request timeout |
| `MOCK_PORTS` | `16` | parallel in-process mock listeners — spreads 4-tuple load to avoid loopback ephemeral-port exhaustion |
| `RAMP_SECS` | `2` | worker start stagger window — avoids thundering-herd SYN bursts at `listen()` backlog |

## What it does

Spawns `MOCK_PORTS` axum servers returning `200 ok`, then drives workers in a tight loop using the same `build_clients` + check executor the production binary uses. Prints rolling RPS during the run and `total / success / rps / p50 / p95 / p99 / error-kind histogram` at the end.

## macOS notes

- `kern.ipc.somaxconn` caps listener backlog at **128** per socket (hard kernel limit)
- Ephemeral src port range: `49152–65535` = **16,384 ports**
- `TIME_WAIT` lingers 30 s, holding closed ports

Linux defaults (ephemeral 32-61k, tunable `somaxconn`) handle 50k HTTP/1 natively.

## Reference numbers

> **Substrate caveat.** Every number below was captured on a developer
> laptop (Apple M1 Pro, 10 cores, 16 GB), except the Allocator section,
> which names its own. Useful for **regression
> detection** ("did this change hurt the hot path?") and for **relative
> comparisons** between commits — **not** for production capacity
> planning. Treat them as floors, not ceilings: a real Linux host on
> server hardware will outperform; a constrained VM will underperform.
> When sizing for production, re-run on the target topology.

### macOS host (M1 Pro, 10 cores, loopback)

| Date | Config | Result |
|---|---|---|
| 2026-05-14 | `CONCURRENCY=50000 MOCK_PORTS=8 RAMP_SECS=10 HTTP2=1 DURATION_SECS=300` | **252,114 rps · 100% success · 75.7M checks · p50 181 ms · p95 283 ms · p99 393 ms** |
| earlier | `CONCURRENCY=50000 MOCK_PORTS=8 RAMP_SECS=10 HTTP2=1 DURATION_SECS=300` | 151,614 rps · 100% success · 45.5M checks · p99 579 ms |
| earlier | `CONCURRENCY=12000 MOCK_PORTS=24 RAMP_SECS=10 DURATION_SECS=300` (HTTP/1) | 27,894 rps · 99.79% success · p99 2.7 s |

The 2026-05-14 run is the current headline: 252 k rps sustained, p99 393 ms,
zero errors over 5 minutes. Captures the hot path with the multi-tenancy
work merged. Native macOS loopback on Darwin 25.4 reaches 50 k concurrent
HTTP/2 without the docker crutch — the older "macOS can't do 50 k loopback"
note in earlier docs is stale.

### Linux container (Docker Desktop VM on Mac)

| Date | Config | Result |
|---|---|---|
| 2026-05-14 | `CONCURRENCY=50000 MOCK_PORTS=16 RAMP_SECS=10 HTTP2=1 DURATION_SECS=300` (10 vCPU allocated) | 17,391 rps · 100% success · 5.25 M checks · p99 4.2 s · 26 timeouts |
| 2026-05-12 | `CONCURRENCY=50000 MOCK_PORTS=16 RAMP_SECS=10 HTTP2=1 DURATION_SECS=300` | 93,350 rps · 100% success · 28.1 M checks · p99 1.8 s · 933 MiB RSS peak |

The 2026-05-14 container run fell far below the 2026-05-12 reference on the same hardware, with CPU not pegged (10 vCPU allocated). At the time this was put down to the Docker Desktop networking layer. That was never verified. Two things had changed between the two runs: the image moved from glibc to a static musl binary, and the probe client moved from reqwest to the custom hyper-util stack. The same checkout ran 252 k rps natively with the new client, which points at the image rather than the client. Which of these cost what was not measured.

### Allocator (2026-12-14)

musl's allocator has one lock that every thread shares. Under a multi-threaded runtime that allocates on every check, the workers queue on it and extra cores do not help. The release binary now uses mimalloc instead.

Same commit, same `Dockerfile` and release profile, one build per allocator, runs alternated. Captured on a different laptop from the rows above (Apple M1 Max, 10 cores, 64 GB) and a different container runtime. The workload differs too: the `HTTP2` switch in the rows above was removed on 2026-05-29, and the binary now opens a fresh connection for every check, as the production prober does (HTTP/1 here, because the mock servers are plain HTTP). So compare the two columns with each other, never with the May rows.

`CONCURRENCY=1000 MOCK_PORTS=16 RAMP_SECS=2 DURATION_SECS=15`, mean of two runs, zero errors in every run:

| CPUs | musl allocator | mimalloc | Gain |
|---|---|---|---|
| 2 | 16,435 rps · p50 50 ms · p99 194 ms | 42,185 rps · p50 6 ms · p99 102 ms | 2.6x |
| 4 | 14,521 rps · p50 63 ms · p99 147 ms | 60,237 rps · p50 11 ms · p99 49 ms | 4.1x |

The musl build is slower on 4 cores than on 2.

`CONCURRENCY=50000 MOCK_PORTS=16 RAMP_SECS=10 DURATION_SECS=300`, 10 vCPU, one run each:

| Allocator | Result |
|---|---|
| musl | 25,975 rps · 36.8% success · 7.9 M checks · p50 2.0 s · p99 5.0 s · about 4.2 of 10 cores busy · 967 MiB memory, mean after warm-up |
| mimalloc | 61,240 rps · 78.7% success · 18.5 M checks · p50 161 ms · p99 2.4 s · about 5.4 of 10 cores busy · 1,075 MiB memory, mean after warm-up |

This one is a stress result, not a clean run: 50,000 fresh connects at once is past what either build completes here, and nearly every error is a connect timeout. It is kept for two things it shows. The musl build left more than half the cores idle while failing most of its checks, and mimalloc used about 110 MiB more memory while running 2.3 times the checks.

A container run is good for comparing two builds against each other. For an absolute Linux number, use a real Linux host (CI runner, staging VM).

