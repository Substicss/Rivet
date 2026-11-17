# Rivet

A small, fast, native downloader and installer for Windows. It takes a link,
or several mirrors of the same file, and downloads over parallel connections
straight to the final location. It resumes after crashes and reboots and
verifies the file while it downloads. There is no browser engine and no
runtime, just two small static executables.

> **Status: milestone (b) of 8.** HTTP(S) downloads with resume, parallel
> segments and mirrors. Archive extraction, routing, resource limits, torrents
> and the GUI follow in later milestones (see [DESIGN.md](DESIGN.md)).

## Executables

| file | what | size (lite, release) |
|---|---|---|
| `rivet-cli.exe` | console / silent / scripted use | about 0.7 MiB |
| `rivet.exe` | GUI (placeholder until milestone (g)) | about 0.2 MiB |

Both are statically linked against the C runtime and depend only on Windows
system DLLs (kernel32, ws2_32, secur32, crypt32, psapi).

## Usage

```bash
rivet-cli https://example.com/big.iso --dest D:\Downloads
```

```bash
rivet-cli https://example.com/big.iso --mirror https://mirror.example.org/big.iso --dest D:\Downloads
```

```bash
rivet-cli https://example.com/tool.zip --dest C:\Tools --sha256 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08
```

```bash
rivet-cli https://example.com/big.iso --dest D:\Downloads --dry-run
```

* **Parallel connections.** When the server supports byte ranges, Rivet
  starts with 4 connections and adds more, up to `--connections` (default 8,
  max 16), while throughput keeps rising. It stops adding on a plateau or when
  the server answers 429/503. An idle connection takes over half of the
  largest remaining range, so a slow connection never holds up the end.
  `--connections 1` forces a single stream.
* **Mirrors.** Each `--mirror` is checked first and used only if it reports the
  same size and supports ranges. New connections go to the source with the
  best measured speed per connection. A source that keeps failing is dropped,
  and the download continues from the others. If a redirect target expires
  mid-download (signed CDN links), Rivet resolves the original link again.
* **Stalls.** A connection that receives nothing for 10 s has its range handed
  to another connection.
* Before any data arrives, it prints every host it's connecting to and every
  redirect hop. HTTPS certificates are always checked by Windows, and an
  HTTPS→HTTP redirect is refused.
* **Ctrl+C** stops the download and keeps the partial file. Running the same
  command again resumes it, even when many separate ranges were in flight.
  `If-Range` makes sure a file that changed on the server is never stitched
  together from two versions. If the file changes mid-download, Rivet starts
  over automatically.
* Partial data lives in `<dest>\<name>.rivet-part`, with resume state in
  `<dest>\.rivet\`. On success the part file is renamed into place, which is
  instant and copies nothing.
* `--sha256`, `--blake3` or `--crc32` verifies while downloading. Ranges that
  arrive out of order are re-read from the OS cache when their turn comes, so
  verification needs no extra RAM.
* `--dry-run` sends 1-byte requests and shows the host chain, size, whether
  the download can resume, how many connections it may use, each mirror's
  status, the target path, overwrite behaviour and free space. It writes
  nothing.
* `--overwrite fail|skip|replace` (default `fail`).
* `--stats` prints wall time and the app's own peak RAM.
* `rivet-cli --help` lists every option.

Exit codes:

| code | meaning |
|---|---|
| 0 | ok, or skipped |
| 2 | usage error |
| 3 | network, server or TLS error |
| 4 | disk error or not enough space |
| 5 | hash mismatch |
| 6 | target exists |
| 130 | stopped by the user |
| 1 | other error |

## Building

Requirements: Rust stable (MSVC toolchain) and Visual Studio 2022 Build
Tools with the C++ x64 workload.

```bash
cargo xtask dist
```

This builds `dist\lite\rivet.exe` and `dist\lite\rivet-cli.exe`, prints their
sizes, and fails if either is over 3 MiB.

```bash
cargo test --workspace
```

This runs 83 tests against a local HTTP server that can drop connections,
stall, throttle each connection, limit concurrent connections, redirect,
return error statuses, and swap the file mid-download. Areas covered:

* parallel speed-up under a per-connection throttle, adaptive ramp-up, and
  respecting a server's connection limit
* mirrors: a fast and a slow source, a mismatched size, an unreachable mirror,
  and a mirror that keeps failing
* stall handoff, expired redirect targets, and a file replaced mid-download
  (never a mixed file)
* resume from scattered ranges, a stale checkpoint with garbage after it,
  cancel rollback, socket-leak checks, hash mismatch, overwrite policies,
  chunked bodies, empty files
* a randomised check that range splitting never loses or duplicates a byte
* a CLI test that force-kills `rivet-cli.exe` mid-download and checks the
  resume

**Smart App Control:** with SAC on, Windows blocks the unsigned executables
Cargo produces (build scripts and test binaries) with "os error 4551". Build on
a machine or VM where SAC is off. Release binaries must be **code-signed** with
a publicly trusted certificate (for example Azure Trusted Signing or an OV/EV
certificate). Otherwise SmartScreen warns and SAC blocks them outright on
users' machines. A self-signed certificate isn't enough.

## Distributing on itch.io

```bash
cargo xtask package
```

This builds the release exes and produces:

* `dist\itch\rivet-<version>-windows-x64\`: the exes, a `README.txt` for
  players, and an `.itch.toml` so the itch app's Launch button opens
  `rivet.exe`
* `dist\rivet-<version>-windows-x64.zip`: the same folder zipped, for
  uploading through the itch.io web page

To upload with itch.io's command-line tool
[butler](https://itch.io/docs/butler/) instead (it only uploads what
changed, and players get patches), run `butler login` once, then:

```bash
cargo xtask package --butler your-itch-name/rivet:windows
```

The `:windows` channel name tells itch.io it's a Windows build. Sign the exes
before a public release (see above).

## Benchmarking

`bench\bench.ps1` measures **time-to-on-disk** for the same file with
rivet-cli, curl, and aria2c if it's installed:

```bash
powershell -ExecutionPolicy Bypass -File bench\bench.ps1
```

```bash
powershell -ExecutionPolicy Bypass -File bench\bench.ps1 -Url https://example.com/big.iso -Runs 2
```

Without `-Url`, it serves generated data from the local test server.

Notes for honest numbers:

* **Loopback isn't a real network.** Windows' default receive-window
  auto-tuning can stall a loopback transfer that also writes to disk, and
  that slows every client. A fixed 1–4 MiB `--recv-buffer` avoids it on
  loopback. On real internet links auto-tuning matches or beats every fixed
  size, and small fixed buffers are much slower, so it stays the default.
* On real downloads, the line or the server is usually the limit, and no
  client beats that. Parallel connections help when a server limits each
  connection, or when one TCP connection can't fill a long, fast link.
* Single runs on a shared link are noisy. Treat differences under about 10%
  as noise.

## Layout

```
crates/rivet-core        engine (no UI): HTTP client, segmented engine,
                         pipeline, resume, verify
crates/rivet-platform    Windows layer: abortable TCP, TLS (SChannel),
                         storage, process stats
crates/rivet-cli         rivet-cli.exe
crates/rivet-gui         rivet.exe
crates/rivet-testserver  local HTTP server with fault injection (tests/bench)
xtask                    cargo xtask dist / package (release, size budget, itch.io)
bench/bench.ps1          time-to-on-disk benchmark
```
