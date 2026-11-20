# Rivet: design doc and risk list

Status: **approved 2026-11-17** with the changes below. These override anything
later in the doc that disagrees.

## 0. Approved decisions

1. **Torrent is a Cargo feature.** The `lite` build (HTTP + archives) targets
   < 3 MB and comes first. The `full` build adds torrent through **librqbit**,
   with a size target of about 5–6 MB. No hand-written torrent engine for now.
   Revisit that only if size really matters.
2. **Two executables** share `rivet-core`: `rivet.exe` (GUI subsystem) and
   `rivet-cli.exe` (console subsystem). This replaces section 3.6.
3. Kept from the draft:
   - the 32 MB RAM reorder window. On overflow it spills to scratch if one is
     set, otherwise it throttles. It never fails.
   - zlib-rs for streaming deflate.
   - the DHT bootstrap host list shown before the job, with a toggle, plus a
     "no DHT" mode.
   - the opt-in Defender exclusion, built last and reverted after a crash.
   - `SetFileValidData` only when already admin, on large unbuffered files.
4. **The elevated helper** runs only the exact job it was launched with.
   * The job spec is serialized by the unelevated parent to a file in a
     per-user directory. Its SHA-256 is passed on the helper's command line.
     The helper refuses to start if the hash doesn't match, and it never
     re-reads the file after that check.
   * IPC is a named pipe with a DACL that grants access only to the current
     user's SID. It uses `PIPE_REJECT_REMOTE_CLIENTS` and
     `FILE_FLAG_FIRST_PIPE_INSTANCE`, and the helper checks the client's
     process ID.
   * Protocol: helper → parent is progress and state only. Parent → helper
     accepts only `Pause | Resume | Cancel | SetLimits(Limits)`, where
     `SetLimits` takes numeric fields only. No paths, no commands, nothing to
     execute. Unknown messages close the pipe.
5. **Binary size is measured at every milestone** (`cargo xtask dist`), and you
   are told before any feature is cut.

---

## 1. Shape of the system

```
            ┌────────────── Limiter layer (token buckets, caps, live-updatable) ─────────────┐
            │                                                                                 │
 Source ──► Reassembler ──► Container decoder ──► Router ──► Sink/Writer ──► Verifier
 Http         reorder window    Zip | 7z | Tar(gz/xz/zst)   glob rules   disk I/O      hashes
 Torrent      (RAM-bounded)     | Iso | Raw                 → dest path  per-drive pool
 Local                                                                                      
            └────────────── Scheduler (connections, segment size, threads, queue depth) ─────┘
                                        │
                              ProgressModel (atomics + snapshot @ ≤10 Hz)
                                        │
                                GUI (Win32)  /  CLI
```

* Every stage is a struct with typed input and output, connected by **bounded
  channels** that carry pooled buffers (`PooledBuf`, fixed-size slabs from one
  `BufferPool`). When the pool is empty, upstream blocks. That gives
  backpressure and a hard RAM cap from the same mechanism.
* The **unit of work is a byte range of a source object**, tagged with
  `(object_id, offset)`. Decoders that can do random access (ZIP, ISO, raw)
  take ranges in any order. Sequential decoders (tar.*, solid 7z folders) take
  them only from the reassembler, in order.
* **Limiter**: one `Arc<Limits>`. Each cap is an `AtomicU64` (0 = unlimited).
  Hot loops do `if cap == 0 { fast path } else { bucket.take(n) }`, so the
  unlimited path costs one relaxed load and a predictable branch. Live changes
  are an atomic store, and the bucket refills every ≤100 ms, so a change takes
  effect in well under 1 s.
* **Scheduler**: a control loop running every 250 ms. It reads throughput per
  connection, per mirror and per disk, then adds or removes connections
  (hill-climb: add one while the gain is ≥5%, back off on a plateau), resizes
  segments and fits queue depths to the RAM budget.
* **ProgressModel**: per-file `AtomicU8 stage` plus byte counters in one flat
  array (cheap enough for 500k files). The UI pulls a snapshot. Nothing in the
  pipeline ever calls into the UI.

### Crate layout (Cargo workspace)

| crate | contents |
|---|---|
| `rivet-core` | job model, pipeline stages, decoders, router, limiter, scheduler, state/resume, presets. No UI. Platform-neutral except behind traits |
| `rivet-platform` | traits `FileSink`, `StorageInfo`, `ProcessLimits`, `Elevation`, `SystemSignals` (fullscreen, battery, metered) + `windows/` impl (windows-sys). Linux impl later |
| `rivet-core::torrent` | thin adapter over librqbit, behind the `torrent` feature (`full` build only); planned as its own crate, built as a module (see 5f) |
| `rivet-gui` (bin `rivet`, GUI subsystem) | native window, owner-drawn process bar and controls, virtual list (built in (g) as one crate; see 5g) |
| `rivet-cli` (bin, console subsystem) | CLI / silent / dry-run entry point |
| `xtask` / `bench/` | release build script, size check, benchmark harness, local test server |

### Key implementation choices

| area | choice | why |
|---|---|---|
| concurrency (changed in (a)) | **blocking I/O, one thread per connection** (≤16) plus writer and verifier threads with 256 KiB stacks. No async runtime in the lite build | 4–16 connections don't need an async runtime. Saves roughly 1 MB (tokio + hyper). Cancel works by shutting down the socket. The `full` build gets tokio through librqbit anyway |
| HTTP (changed in (a)) | **own HTTP/1.1 client** on `httparse`: Content-Length, chunked and close-delimited bodies, redirects, Range/If-Range. TLS ALPN offers `http/1.1` only | body bytes go straight from the socket into pooled aligned buffers with no allocation (the spec's hot-loop rule). Range segments need separate TCP connections anyway (see section 2). HTTP/2 came later with its own small codec (5k), used when a server needs it or with `--http2`. |
| TLS | **SChannel** (OS TLS) via `schannel`/`tokio-native-tls` with ALPN | validation by the OS cert store, always on. Roughly 1 MB smaller than rustls+ring. Linux build will use rustls |
| deflate | libdeflate for whole entries ≤ buffer budget, `zlib-rs` streaming for larger ones | libdeflate cannot stream (see 3.4) |
| zstd | `zstd` (libzstd, decoder-only build) | see 3.4 on threading |
| xz/lzma | liblzma via `xz2`/`liblzma-sys`, MT stream decoder for multi-block xz | fastest available decoder, parallel where blocks exist |
| 7z | `sevenz-rust2` (pure Rust) behind our streaming adapter | LZMA/LZMA2/BCJ/PPMd coverage |
| hashes | `sha2` (SHA-NI via cpufeatures), `blake3` (SIMD), `crc32fast` (PCLMUL) | runtime CPU detection |
| disk | positioned sync writes on a per-drive writer pool, overlapped+IOCP for the unbuffered big-file path | simplest fast path. IOCP only where queue depth matters. Benchmark decides |
| UI | windows-sys, plain Win32 + owner draw, GDI DIB for the process bar, `LVS_OWNERDATA` list view | ~300 KB, starts in <30 ms |
| config | TOML for presets (human-edited), compact binary for resume state | avoids carrying two serde formats in hot paths |
| binary | MSVC target, `+crt-static`, profile from the spec, per-crate `opt-level` overrides | no DLLs |

---

## 2. How the hard parts work

**Segmented and mirrored HTTP.** HEAD/GET probe gives size, `Accept-Ranges`,
a strong ETag or Last-Modified, and whether the protocol is h1 or h2. Segments
are taken from a shared work queue. The fastest connection steals the tail of
the slowest one ("endgame" duplicate request on the last segment). Mirrors are
probed with a 1 MB range race. Every mirror must agree on size and validator,
otherwise it is dropped with a visible warning. **HTTP/2 note:** multiple range
streams on one h2 connection share one TCP congestion window, so for segmenting
we open N separate connections (one stream each). h2 still wins for many
small requests (ZIP directory probe, many-file mirrors).

**Pipelined extraction without a temp file.**
* *Raw file*: each segment is written at its own offset. No reordering.
* *ZIP* (best case): range-fetch the EOCD and central directory (plus ZIP64
  records) first, then schedule **entries** as independent work items. Small
  entries are fetched whole and decoded with libdeflate. Large entries are
  split into windowed segments and decoded in order with zlib-rs. Several
  entries decode in parallel on the CPU pool.
* *Sequential streams* (tar.gz/xz/zst, solid 7z folder): parallel connections
  fetch inside a **sliding reorder window** in front of the decode cursor
  (default 32 MB, shrinks under the RAM cap). Out-of-order bytes wait in pooled
  buffers. If the head of the window stalls, it is re-requested from the
  fastest connection or mirror.
* *No Range support*: single stream. ZIP falls back to local-header parsing
  (see risks). 7z without Range cannot stream (header is at the end), so it
  needs a scratch location or spooling the archive. The plan shows this
  before the job starts.

**Resume.** The state file `<dest>\.rivet\job.state` is small, written
atomically (write+rename) about every 2 s. It records the validator, completed
byte ranges per object, and completed entries per archive. Raw and ZIP resume
at range or entry granularity. Solid streams resume from the last independent
block boundary (xz block, zstd frame, 7z folder) because decoder state cannot
be checkpointed.

**Writer.** All directories are created up front from the plan. Files are
preallocated with `SetFileInformationByHandle(FileAllocationInfo/EndOfFile)`.
Big files (≥256 MB) on SSD use `FILE_FLAG_NO_BUFFERING|WRITE_THROUGH` with
4 KiB-aligned pool buffers, and the unaligned tail is written through a second
buffered handle. Many small files use buffered writes and **parallel
`CloseHandle`** (Defender scans on close, so close is the real bottleneck).
There is one `FlushFileBuffers` pass at the end. HDD or SSD comes from
`IOCTL_STORAGE_QUERY_PROPERTY(StorageDeviceSeekPenaltyProperty)`: on HDD,
1 writer with large sequential writes. On SSD/NVMe, 4–8 writers.

**Elevation.** The GUI never runs elevated, because UIPI would block drag and
drop from Explorer. When the plan touches a protected path, Rivet starts
`rivet-cli.exe --worker <job-file> <sha256>` through `ShellExecuteEx("runas")`
at that moment. Section 0.4 has the job pinning and pipe ACL rules.
The elevated worker runs the job engine, and the unelevated GUI reads progress
over a named pipe. The same broker handles the Defender exclusion and the
uninstall registry entry.

**Process bar.** Files are binned into pixel columns (500k files on 600 px
gives about 830 per column). Each column takes the colour of its least-advanced
stage, with brightness for the fill fraction. It is rendered into a 32-bpp DIB
with one `StretchDIBits` per frame, at 10 Hz maximum, and only when the
snapshot changed.

---

## 3. Spec conflicts and my recommendations

### 3.1 Binary < 3 MB vs librqbit (superseded by 0.1: librqbit behind a feature)
librqbit pulls in a large dependency tree (its own HTTP API, serde stack and
tracing). On its own it would likely use most of the 3 MB budget.
**Recommend:** a minimal in-house engine in `rivet-torrent`: BEP 3/9/10
(metadata over ut_metadata)/5 (DHT, client only)/11 (PEX)/19 (web seeds)/
15 (UDP trackers), with no uTP in v1. Target ≤500 KB. It reuses our HTTP,
buffer pool, limiter and writer. Cost: milestone (f) becomes the largest one.
Alternative: put librqbit behind a cargo feature and accept a larger
"full" build.

### 3.2 Projected binary size is tight
Rough estimate: tokio+hyper+h2 ~1.0 MB, decoders ~0.7 MB, torrent ~0.4 MB,
hashes ~0.15 MB, UI ~0.3 MB, the rest ~0.3 MB. Total about 2.9 MB.
**Recommend:** measure with `cargo bloat` at the end of every milestone and
fail the build script above 3 MB. If the budget gets tight, use these levers
in order: opt-level "s" for cold crates, a decoder-only zstd build, dropping
BLAKE3's AVX-512 path, and making 7z/ISO optional features. I will tell you
before taking any of them.

### 3.3 "No temp files" + parallel segments + RAM cap
For solid formats, out-of-order bytes must live somewhere. **Recommend:**
the RAM-bounded reorder window from section 2, with no disk spill unless a
scratch location is set. The trade-off: under a tiny RAM cap, solid archives
download with less parallelism. At 1 Gbps a 32 MB window is about 250 ms of
data, which I expect to be enough. I'll confirm with benchmarks in (c).

### 3.4 Decompressor claims that need correcting
* **libdeflate has no streaming API.** It decodes whole buffers only. Use it
  per ZIP entry and gzip member when they fit the buffer budget, and zlib-rs
  otherwise.
* **libzstd has no multi-threaded decompression.** It only parallelises
  compression. Parallel decode is possible only for multi-frame or seekable
  zstd. Single-frame .zst decodes at about 1–1.5 GB/s on one core, which is
  usually faster than the disk.
* **xz** decodes in parallel only when the file has multiple blocks
  (`xz -T` output does, plain `xz` does not).

### 3.5 DHT/trackers vs "no network calls except the sources the user gave"
Trackers and peers come from the torrent itself. DHT bootstrap nodes
(router.bittorrent.com and similar) do not. **Recommend:** DHT ON for magnets
without trackers, and the bootstrap hosts listed in the pre-start screen with a
toggle. Clipboard detection is local only and never goes on the network.

### 3.6 Single exe for GUI and CLI (superseded by 0.2: two exes)
A GUI-subsystem exe has no console, so `rivet --silent` from cmd returns
immediately and its output interleaves with the prompt. A console-subsystem exe
flashes a console when double-clicked. **Recommend:** console subsystem plus the
Windows 11 24H2 `consoleAllocationPolicy=detached` manifest, so Explorer
launches get no console (I need to verify this in (h)). On Windows 10, fall
back to an immediate `FreeConsole`, which may flash briefly. Until (g) the CLI
is the main interface, so this doesn't block earlier milestones.

### 3.7 Defender exclusion
This works, but adding Defender exclusions is behaviour that AV heuristics and
corporate policy watch for. It can be blocked by GPO or Intune
(`DisableLocalAdminMerge`), and it may hurt SmartScreen and AV reputation for
the whole exe. **Recommend:** keep it as spec'd (opt-in, default off,
UAC-gated) and build it last (h). Write a revert marker before adding the
exclusion, so a crash leads to a revert on the next launch.

### 3.8 SetFileValidData
If the process crashes before every byte is written, the file exposes old disk
contents to anyone who can read it. It needs admin
(`SE_MANAGE_VOLUME_NAME`). **Recommend:** use it only in an elevated worker,
only on the unbuffered big-file path, and only with resume tracking written
ranges (never trusting file size).

---

## 4. Risk list

**Streaming extraction, per format**
| format | risk | mitigation |
|---|---|---|
| ZIP | stored (method 0) entries with a data descriptor (bit 3) have no size in the local header, so they can't be streamed without Range | Range is almost always available. Otherwise spool only that entry. Clear message |
| ZIP | ZIP64, split/spanned archives, AES/ZipCrypto encryption | ZIP64 supported. Split and encrypted archives are refused at plan time with a clear error |
| ZIP | zip-slip (`../`), absolute paths, `:` (ADS), reserved names (CON, NUL), trailing dots/spaces, case-only collisions | path sanitiser in the router with unit tests. Collisions follow the overwrite policy |
| 7z | header at the end of the file, and often LZMA-compressed | range-fetch the tail first. Torrents prioritise the last pieces |
| 7z | solid block is strictly sequential | parallel across folders only. Inside a folder, the reorder window |
| tar.* | sequential only, no index | windowed reordering. Resume at a compressed block boundary |
| ISO | Windows ISOs are UDF-bridge, and >4 GB files (install.wim) exist only in UDF | ISO9660+Joliet first, UDF 2.01 read support in (c) or (h) (sizeable) |
| any | corrupt or truncated archive mid-stream after files were written | roll back every file this job created (tracked in the plan). Verify mode re-checks |

**Torrent + streaming extraction**
* Pure sequential picking hurts the swarm and slows downloads. Use a
  **windowed** picker: rarest-first inside a window in front of the decode
  cursor, and normal rarest-first beyond it.
* Selective files: a piece that spans a selected and an unselected file must be
  downloaded and hashed whole. Bytes for unselected files go to a small
  `.rivet\pieces` boundary file, the only unavoidable scratch data, which is
  deleted at the end.
* Pieces map across multiple routed files and drives, so the writer takes
  `(file, offset)` lists rather than assuming one file per piece.
* Web seeds (BEP 19) let the HTTP engine fill pieces in hybrid mode. Mixed
  sources must hash-verify identically.

**Windows I/O quirks**
* `NO_BUFFERING` needs sector-aligned offsets, lengths and buffer addresses,
  and the tail goes through a buffered handle. Detect the sector size per
  volume (4Kn and 512e drives exist).
* `WRITE_THROUGH` (FUA) is slower on some consumer NVMe drives. Benchmark
  `NO_BUFFERING` with and without it before choosing the default.
* Long paths: always use the `\\?\` prefix internally.
* FAT32 has a 4 GB file limit, and exFAT/FAT can't preallocate the same way.
  The plan checks the filesystem as well as free space.
* Defender scans on `CloseHandle`, which dominates many-small-file installs.
  Close handles in parallel on a small pool.
* Preallocating many small files costs more than it saves. Preallocate only
  above ~1 MB.

**Job Objects, CPU Sets, priorities**
* `JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP` suspends threads for the rest of each
  scheduling interval. That causes bursty stalls, which can collapse TCP
  throughput. Internal back-off (fewer threads, paced work) does the main job,
  and the Job Object is only the backstop.
* The process may already be inside a job (some launchers, CI). Nested jobs
  work on Windows 8+, but an outer job's limits win.
* CPU Sets are a preference with only partial interaction with affinity, and
  machines with >64 logical CPUs span processor groups. Use
  `SetProcessDefaultCpuSets` and verify where threads actually run in tests.
* EcoQoS (`ProcessPowerThrottling`) only fully takes effect on Windows 11. On
  Windows 10 it is best-effort.
* `PROCESS_MODE_BACKGROUND_BEGIN` sets I/O to *very low*, which can stall
  completely under contention. That's acceptable for the "Background" profile,
  but the UI must show "limited by background mode".
* Limit tests at ±5–10%: CPU % is noisy on short runs. Tests run ≥20 s and
  measure job CPU time via `QueryInformationJobObject`. The RAM cap is asserted
  on private bytes, never on the OS file cache.

**Other**
* Many CDNs throttle or ban more than N connections per client. Default to a
  maximum of 8, hard maximum 16, and back off on 429/503.
* Servers that ignore Range return 200 with the full body. Detect this on the
  first segment, cancel the others, and switch to a single stream.
* Weak ETags can't be used with If-Range. Fall back to Last-Modified, or to no
  resume, and say so.
* Win32 dark mode for common controls (the list view header, scrollbars) uses
  undocumented uxtheme ordinals. Owner-draw where possible, use the documented
  DWM title-bar attribute, and accept light scrollbars if needed.
* Unsigned exe: SmartScreen will warn. Code signing (ideally EV, or Azure
  Trusted Signing) is a release task for you.
* The benchmark against Chrome or Edge needs scripted downloads (CDP) plus
  scripted extraction (Expand-Archive and 7-Zip) to be repeatable. It will
  report results honestly, including the cases where the line or server is
  the limit.

---

## 5. Milestone (a): single HTTP file to disk with resume

Scope:
* Workspace skeleton, release profile, `xtask dist` (build, strip, size check
  < 3 MB, prints size).
* `rivet-core`: `BufferPool`, `HttpSource` (single connection, h1/h2,
  SChannel TLS), probe (size, ranges, validator), `FileSink` (preallocate,
  positioned writes), streaming SHA-256/BLAKE3/CRC32 verifier, state file with
  atomic writes, resume through If-Range, cancel with rollback of partial files.
* CLI: `rivet-cli --url URL --dest DIR [--sha256 HEX] [--dry-run] [--silent]`,
  with exit codes and a one-line live status.
* Tests: unit tests (state file round-trip, corrupt state is ignored, hash
  vectors). Integration tests against an in-process test server (hyper) with
  Range on/off, ETag change between runs, connection drops at a random byte,
  slow trickle. A crash test kills the child process mid-download, resumes and
  checks the hash.
* Bench: `rivet bench` compared with curl on a local server and one public
  large file, reporting time-to-on-disk.

Done when: all tests pass, a 1+ GB download resumes correctly after
`taskkill /f`, the release exe is below 3 MB, and idle and active RAM are
measured and reported.

---

## 5b. Milestone (b): parallel segments and mirrors (built)

* **Engine** (`rivet-core/src/segmented.rs`): segments are owned by one
  connection at a time. Idle connections take an unowned segment (lowest
  offset first) or split the largest one in half, aligned to 64 KiB, never
  below `min_split`. Bytes are committed under the scheduler lock, so a byte
  is written exactly once even while ranges are being split. This is
  property-tested with randomised reads, splits and steals.
* **Adaptive count:** start at 4 and add one connection per 2 s while total
  throughput rises by at least 10%, up to `--connections` (default 8, max 16).
  If throughput drops by more than 10% after an add, remove that connection
  and stop.
* **Server connection limits** (429/503): the target is capped at the number
  of connections the server is actually serving. No new connections open for
  at least 3 s, or longer if Retry-After says so, and connections above the
  target retire at their next segment boundary. A real public test server
  that allows one connection per client showed why this matters. An earlier
  version kept reopening rejected connections and ended up 7× slower than a
  single stream. The fixed engine settles on one connection in about a second
  with no retry storm.
* **Mirrors:** probed with `Range: bytes=0-0` and used only if they report the
  same size and support ranges. Each mirror keeps its own validator for
  `If-Range`. New connections go to the best throughput per connection, with
  unmeasured sources first. After 5 broken connections without a clean
  segment finish, a mirror is dropped, provided other sources remain. A
  redirect target answering 401/403/404/410 is re-resolved from the original
  link (expired signed CDN URLs).
* **Stalls:** a connection with no data for `stall_timeout` (10 s) has its
  socket aborted and its segment returned to the pool.
* **Abortable sockets** (`rivet-platform`): on Windows, `shutdown()` from
  another thread doesn't wake a thread blocked in `recv`. Sockets therefore
  poll every 250 ms below TLS and check an abort flag. Cancel and stall
  handoff now take at most about 250 ms even on a dead connection. This also
  fixed the milestone (a) cancel path.
* **Resume** now tracks any set of byte ranges (`RangeSet`), not just a
  prefix. Verification hashes strictly in order: out-of-order ranges are
  re-read from the OS cache when the contiguous frontier reaches them, so it
  needs no extra RAM.
* **File changed mid-download** (primary answers an `If-Range` request with
  200): the job stops, discards the part file and restarts once.

Known limits and trade-offs:
* When a range is split, the connection that loses the back half drops its
  socket at the boundary. Whatever the server already sent is discarded, up
  to one TCP window per split. Every dynamic-splitting downloader has this
  cost.
* There are no duplicate "endgame" requests. Splitting down to `min_split`
  plus the stall handoff covers slow tails.
* HTTP/2: built later without the `h2` crate (see 5k).
* Writing far ahead in a preallocated file makes NTFS zero-fill the gap below
  the furthest write, an extra write the OS cache mostly absorbs.
  `SetFileValidData` (admin only, approved for large unbuffered files)
  removes it. That arrives with the unbuffered writer.

## 5c. Milestone (c): streaming extraction (built)

* **One extraction engine, three inputs.** Every format reads its input
  strictly front to back from a `BufRead`:
  - the **Reassembler**: download buffers re-ordered in RAM, no archive on disk;
  - the **FollowReader** (`--keep-archive`): the part file, read up to its
    contiguous downloaded prefix;
  - a plain local file.
* **Streaming window.** Connections stay within
  `[consumed, consumed + window)` (16 MiB by default). Segments are handed out
  and split only inside the window, and a connection that reaches its edge
  pauses (TCP backpressure) without counting as stalled. The buffer pool is
  sized to `window/buf + window/min_split + 2·conns + 4`, so the connection
  holding the next needed byte can always get a buffer (no deadlock). If the
  extractor stops for any reason, it closes the pool, which releases every
  paused connection.
* **Formats:**
  - zip: stored, deflate, zstd and xz entries; ZIP64; data descriptors;
    CP437 and UTF-8 names; NTFS, Unix and DOS timestamps; self-extractor
    prefixes.
  - tar: ustar, GNU long names, pax, base-256 sizes, header checksums.
  - gzip (multi-member), xz (multi-threaded decoder, 256 MiB threading memory
    cap), zstd, and those three wrapping a tar or a single file.
  - 7z: through `sevenz-rust2` (decode-only build), from a file.
* **zip index first.** On a server with ranges, the end-of-central-directory
  record and the central directory are fetched with range requests before
  streaming. This makes stored entries with data descriptors streamable, and
  gives up-front space checks and exact sizes and CRCs. Without ranges,
  deflate entries still stream (self-terminating). Stored entries with
  descriptors fail with a clear message suggesting `--keep-archive`.
* **Output.** 4 writer threads create, write, close and timestamp files in
  parallel (Defender scans on close). Files of 1 MiB or more are
  preallocated. Directories are created as needed, and created ones are
  tracked. Path safety: zip-slip, absolute paths, drive letters, ADS `:`,
  dot-only components and the `.rivet` state folder are refused; reserved
  device names are renamed. Case-only collisions are an error.
* **Overwrite.** fail, skip or replace. Replacements go to `*.rivet-new` and
  are renamed only after the whole job, including the archive hash check,
  has succeeded.
* **Resume.** An append-only log in `.rivet/<key>.done`, tagged with the
  archive's size and ETag. `!path` marks ownership before a file's first
  byte, and `size<TAB>path` marks it finished. A rerun skips finished files
  of the same archive version and may overwrite its own partial files. A
  different version means nothing is skipped and everything is rewritten.
* **Integrity.** With `--sha256` and friends, the archive hash is computed on
  the in-order stream and checked *before* commit. A mismatch rolls back
  every extracted file. A damaged archive stops the download early and rolls
  back.
* **Size:** `rivet-cli.exe` went from 0.68 MiB to 1.36 MiB for all decoders
  (budget 3 MiB).

Known limits and trade-offs:
* **7z isn't pipelined** (superseded later: see 5j).
* **Streaming resume re-downloads the archive** (finished files are
  skipped, not re-written). Starting the download at the first unfinished
  zip or tar entry is a possible optimisation. `--keep-archive` resumes
  byte-exactly.
* zlib-rs is used for all deflate, including small zip entries. libdeflate
  (whole-buffer) is a possible later speed-up for small entries; it isn't
  needed to keep up with the network today.
* Not supported yet: bzip2, lzma-in-zip (ISO/UDF came in (h), part 4),
  encrypted archives, GNU sparse tar entries. Symlinks and hard links are
  skipped with a warning.
* Extracted files aren't fsynced individually, per the spec. After a power
  loss (not a crash) the resume log can list files whose data never reached
  the disk. Verify/repair (milestone (h)) will cover that.
* xz archives made with very large dictionaries (`xz -9`: 64 MiB) need that
  much decoder RAM, beyond the 64 MB active budget, because the format
  requires it.

## 5d. Milestone (d): routing rules and component picker (built)

* **Globs** (`route/glob.rs`):
  - case-insensitive, with `*`, `**`, `?` and `[a-z]` / `[!...]`;
  - no `/` means a name match at any depth, a pattern with `/` is anchored,
    and a trailing `/` means the folder and its contents;
  - a match on a folder covers everything inside it;
  - `..` is refused.
* **Rules** (`route/mod.rs`): `PATTERNS -> TARGET`, first match wins, and
  unmatched entries go to `--dest`. The matching pattern's literal leading
  folders are stripped (`assets/**` puts `assets/x` at `TARGET\x`). Name
  patterns keep the whole relative path. Relative targets resolve against
  `--dest`.
* **Picker:** `Selection { include, exclude }`. A file is installed if it
  matches some include (or none are given) and no exclude.
* **Sink integration:** every entry goes through `Router::place()`.
  - Collisions are checked on the final Windows path, so two entries routed
    onto one file is an error.
  - Rollback covers every target folder, including folders it created.
  - The resume log stays keyed by archive path and is re-routed on rollback.
  - The install report lists full destination paths.
* **Links:** `--link` creates NTFS directory junctions
  (`FSCTL_SET_REPARSE_POINT`, mount-point tag) for `dir/**` / `dir/` rules
  after a successful commit. They need no admin rights and work across local
  volumes, but not to network shares. An existing empty folder is replaced;
  a non-empty one gives a warning. File-level rules can't be linked (that
  would need per-file symlinks, which require privileges); `--link` says so.
* **Per-drive space:** placements are grouped by volume root
  (`GetVolumePathNameW`) and checked against free space before anything is
  written, whenever sizes are known (zip index, 7z header). The dry run
  shows the same numbers.
* **Preview:** entries are listed without extracting:
  - local zip: central directory;
  - local 7z: header;
  - local tar family: a header scan, decompressing as needed;
  - remote zip: central directory via range requests.

  `--dry-run` prints targets, junctions, excluded files and drives; `--list`
  prints every file → destination.
* **Not downloading excluded entries:** for a zip with a known index on a
  range-capable server, the byte spans of unselected entries are marked done
  and the segmented engine never requests them. The first request becomes a
  1-byte probe, so no open-ended stream is started. Readers implement
  `Source::skip_forward`: the reassembler jumps (dropping any straddling
  data), the follow reader just moves its position, and other readers read
  and discard. Skipping is disabled when a whole-archive hash is requested,
  because every byte is needed.

Known limits and trade-offs:
* Administrator-only targets (e.g. under Program Files) are flagged in the
  preview. Writing there fails with a clear "needs administrator rights"
  error. The elevated helper (approved design 0.4) arrives with the polish
  milestone.
* Routing for streamed tar.* can't be previewed for remote archives (no
  index). Its layout shows once extraction starts.
* No presets yet (saving routes and picks as JSON/TOML is milestone (h)),
  and no in-archive manifest.
* The checkbox tree UI is milestone (g); the CLI uses `--include` /
  `--exclude`.

## 5e. Milestone (e): resource limits and profiles (built)

* **`Limits`** (`rivet-core/src/limits.rs`): one shared object of atomics
  per job (`Arc`), changeable live through `Limits::set`. `LimitSettings` is
  the plain form used by profiles, the CLI and later presets and the GUI.
* **Token buckets** for download, upload (torrents, (f)) and disk writes.
  With a cap of 0, `take` is one relaxed load and a branch (measured at
  0.2 ns). Capped: debt-based, so takers sleep in ≤25 ms slices and re-read
  the rate each slice. A changed cap applies within one slice, a lifted cap
  releases waiters at once, and a stop wakes them. Reads are paced to about
  50 ms of the cap. Per-connection caps are a bucket per connection, synced
  from the shared setting.
* **Wiring:**
  - every network read (single stream and segments): download bucket +
    per-connection bucket;
  - part-file writer and extraction writers: disk bucket, low I/O priority
    per handle (`FileIoPriorityHintInfo`);
  - segmented engine: live connection ceiling (the starting count is clamped
    too) and live RAM retargeting;
  - decoders and output writers: thread budget.
* **RAM:**
  - The buffer pool has a live limit. Lowering it frees buffers as they
    return, and a RAM budget only ever lowers the preferred count.
  - Streaming derives buffer size, count, window, connections and minimum
    split from the budget (`stream_plan`), keeping the no-deadlock invariant.
  - When the cap is lowered mid-stream, the connection holding the next
    needed byte may take a few "urgent" buffers over the limit, so it can
    never be starved.
  - Peak buffer bytes are reported. The OS file cache isn't capped and isn't
    claimed to be.
* **CPU:**
  - `--cpu` uses a Job Object hard cap (`JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP`).
  - The thread budget is also cut to what the cap can keep busy
    (`ceil(cap% × CPUs)`), and to the number of selected cores. A hard cap
    alone let 16 decoder threads overshoot within each scheduling interval
    (11.6% measured for a 10% cap); with the app backing off, it measured
    10.2–10.3%.
  - Core selection uses CPU Sets (`SetProcessDefaultCpuSets`). EcoQoS uses
    `ProcessPowerThrottling`. Priority uses `SetPriorityClass`; background
    mode uses `PROCESS_MODE_BACKGROUND_BEGIN/END`, ordered after the priority
    class.
* **Profiles:** max-speed, balanced (the default), quiet and background,
  with explicit flags layered on top. `custom` = a profile plus overrides;
  saving named profiles is part of presets in (h).
* **Reporting:** the progress line shows the app's private bytes and a
  "limited by" hint from bucket wait time, the CPU-use-vs-cap ratio and time
  paused at the streaming window.
* **Testing:** OS-level controls can't be applied inside the shared test
  process (a Job Object can't be left once joined), so CPU-cap and
  core-selection tests drive `rivet-cli.exe` and read its `--stats`.

Known limits and trade-offs:
* Live changes from the CLI are typed console commands; the GUI ((g)) gets
  sliders.
* Auto-throttling (fullscreen, battery, metered network, busy system),
  schedules and the adaptive "stay under X% system CPU" mode came in (h),
  part 3.
* "Max concurrent writers / I/O queue depth" maps to the thread budget for
  output writers. The unbuffered (`NO_BUFFERING`) big-file writer, which
  avoids pushing other programs' data out of the OS cache, isn't built yet;
  it comes with `SetFileValidData` in (h).
* The upload cap had nothing to throttle until torrents; since (f) it drives
  librqbit's upload rate limit.

## 5f. Milestone (f): torrents and magnet links (built, `full` build)

* **Where:** `rivet-core/src/torrent/` behind the `torrent` Cargo feature
  (it replaced the separate `rivet-torrent` crate planned in section 1).
  `cargo xtask dist --full` builds it into `target/full` and `dist/full`; the
  lite build doesn't contain any of it and says so when given a magnet link
  or a `.torrent`.
* **Flow, the same as an HTTP job:** `Torrent::open` starts librqbit and
  fetches the metadata: from the `.torrent` file, from its URL, or for a
  magnet link from peers (with a timeout). It returns a `TorrentPlan` with
  the file list, where each file goes, the DHT bootstrap hosts and tracker
  hosts that will be contacted, and per-drive space. `--dry-run` / `--list`
  stop there. `Torrent::download` then fetches only the picked files.
* **Storage straight to the destination:** a custom librqbit
  `StorageFactory` (`torrent/storage.rs`) gives each torrent file its routed
  path.
  - Picked files are written to `<destination>.rivet-part` (sparse, low I/O
    priority if asked, disk cap applied per write) and renamed into place
    when the torrent completes. Handles are opened with delete sharing, so
    the rename also works while seeding.
  - Bytes of files that weren't picked but share a piece with a picked one
    go to scratch files under `.rivet\t-<hash>\`, deleted at the end. No
    stray partial files appear in the install folder (tested).
  - A file this job created and hasn't written yet reports "missing" to
    librqbit's start-up check, so a fresh job doesn't hash gigabytes of
    zeros.
  - Resume: a `.rivet-part` from an earlier run is re-verified piece by
    piece by librqbit and only missing pieces are fetched.
  - Cancel removes every file and folder the job created; a stop keeps them.
* **Picker and routes:** `--include` / `--exclude` / `--route` / `--link`
  apply to the torrent's files (paths inside the torrent, made safe with the
  same zip-slip rules as archives). A multi-file torrent goes into
  `dest\<torrent name>` by default. Existing destinations follow
  `--overwrite`: fail, skip (the file isn't downloaded) or replace.
* **Archive torrents** (one file that is a zip, tar, tar.* or .gz/.xz/.zst):
  extracted into `dest` *while they download*. A bridge (`torrent/bridge.rs`)
  turns librqbit's file stream into a blocking reader for the normal
  extractors; librqbit fetches the pieces right after the read position
  first, so this is the "windowed" picker from section 4. For zip, the
  central directory is read first (the last pieces are fetched first).
  7z is extracted once complete. The archive itself sits in `.rivet` and is
  deleted afterwards unless `--keep-archive`. The picker and routes then
  apply to the archive's entries.
* **Limits:** download and upload caps map to librqbit's session rate limits
  and follow live changes (`down 5M`, `up 1M`). Peers per torrent = 10 × the
  connection setting (a swarm needs more, slower connections than an HTTP
  server). The disk cap and low I/O priority apply in the storage, and the
  thread budget sizes the tokio runtime.
* **Network footprint and privacy:**
  - DHT on by default, `--no-dht` to turn it off; its bootstrap hosts are
    printed before the job (decision 0.3). Trackers can be turned off with
    `--no-trackers`; `--peer` adds peers by hand.
  - Nothing is saved: no DHT routing table, no session state, no
    fast-resume files.
  - Local peer discovery (LSD multicast) and UPnP are off.
  - Nothing listens for incoming connections unless `--listen-port` is
    given. Seeding without it still uploads to peers we connect to.
  - With DHT on, Windows may ask once whether to allow Rivet through the
    firewall (the DHT uses a UDP socket). Declining doesn't stop outgoing
    DHT lookups.
* **TLS:** librqbit's default HTTP client bundles rustls with the aws-lc
  crypto library. The full build instead switches reqwest to `native-tls`,
  which is SChannel on Windows, with certificates checked by Windows like
  the rest of Rivet. Piece hashing uses the OS crypto API. Together this
  took the full rivet-cli.exe from 7.9 MiB to 6.0 MiB.
* **Seeding:** `--seed` keeps uploading after completion until Ctrl+C,
  `--seed-ratio R` and `--seed-time MIN` stop it earlier. Files are already
  in their final place while seeding.
* **Testing:** a librqbit seeder on 127.0.0.1 (no DHT, trackers or LSD) in
  the test process. The tests cover:
  - multi-file, magnet (metadata from the peer), and `.torrent` sources;
  - selection without stray files, and routes;
  - zip and tar.gz extracted while downloading, 7z after completion, and
    `--keep-archive`;
  - the download cap, cancel rollback, interrupt and resume, overwrite
    policies, and seeding for a set time;
  - a CLI end-to-end run with `--dry-run` and `--stats`, and the lite
    build's "needs the full build" error.

Known limits and trade-offs:
* **No web seeds (BEP 19 / `url-list`)** (superseded later: see 5l).
* Only single-archive torrents are extracted. A multi-file torrent with
  archives inside is installed as files.
* The torrent's own piece hashes are the integrity check; `--sha256` and
  friends apply to HTTP jobs only.
* After a stop, an archive torrent's extraction restarts reading the archive
  from the start (the downloaded part is local by then). It keeps a resume
  log like a local extraction, but this path doesn't have its own test yet.

## 5g. Milestone (g): native GUI (built)

* **Where:** `crates/rivet-gui` (the `rivet` binary), plain Win32 through
  windows-sys. It replaced the separate `rivet-ui-win32` crate planned in
  section 1. With `--features torrent` (the full build) the GUI also takes
  magnet links and .torrent files.
* **Layout (Rufus-style, one small window):** source field (paste, Browse,
  or drop a file), the host and security line shown before anything starts,
  destination, an options row (profile, extract, keep archive, link folders,
  overwrite policy, and DHT / seed for torrents), the file process bar, a
  two-line status, and a big Start button. Details and Limits expand below.
* **Controls:** standard Win32 controls where they bring behaviour for free
  (text input with IME and screen readers, dropdowns, sliders, the virtual
  list, the checkbox tree), themed for dark and light mode. Owner-drawn
  where the look matters: the process bar, the toggles, the tabs, the
  buttons, the usage meters. Dark mode follows the system setting
  (registry, `WM_SETTINGCHANGE`); dark title bar through DWM; dark control
  themes through `SetWindowTheme` and uxtheme's app mode (silently light on
  Windows versions without it).
* **File process bar:** one block per file, width by size, coloured by
  stage (waiting, downloading, extracting, writing, done, skipped, failed)
  and filled by progress. A raw single file is shown as 512 chunks of the
  download (arrived, on disk, verified). For an archive that streams over
  HTTP, a thin band along the top shows which parts of the archive have
  arrived, so parallel connections are visible. Rendered into a pixel buffer
  and drawn with one `SetDIBitsToDevice` call. With 500k files, each pixel
  column is drawn once.
* **Engine support** (`rivet-core`):
  - `items.rs`: the byte map (512 blocks, always on, about 8 KB) and an
    opt-in per-file table (`Progress::with_items`). The extraction sink and
    the torrent job fill the table; the CLI doesn't pay for it.
  - `limits::Monitor`: live rates, CPU, RAM and the "limited by" hint,
    shared by the CLI progress line and the GUI meters.
  - `Selection::skip`: exact paths left out by the checkbox tree, checked
    per path component (fast with hundreds of thousands of entries).
  - `Torrent::reselect`: change picks and routes after the metadata is in,
    without fetching it again.
* **Details panel:**
  - Files: virtual list (`LVS_OWNERDATA`; rows are drawn on demand, so 500k+
    entries cost nothing extra), columns name, size, destination, stage and
    speed; click a header to sort, type to filter; live totals and per-stage
    counts. After the job it is the install report, exportable to CSV, with
    Open folder.
  - Pick files: folder tree with tri-state checkboxes, filled lazily as
    folders open. Unchecked files aren't installed, and for torrents not
    downloaded.
  - Routes & layout: one rule per line, and a live preview of what goes
    where, per target folder and per drive, with space checks.
* **Limits panel:** a slider, a number field and a live meter per limit
  (download, upload, disk, CPU, RAM, threads, connections), plus the profile
  dropdown. Changes apply to the running job within a second. The status
  line names the bottleneck ("Limited by download cap").
* **Behaviour:** redraws at most 10 times a second from the shared progress
  counters; the job runs on a worker thread. Enter looks a source up or
  starts; Tab moves through the controls; mnemonics on every button. No
  modal dialogs except the file and folder pickers the user opens; errors go
  to the status line with what to do next. A link on the clipboard at start
  fills the source field, but nothing is contacted until the user presses
  Enter. Pause keeps partial data (Resume continues), Cancel rolls back.
  Closing the window during a job pauses it first.
* **Start-up and memory:** the Details and Limits panels are created the
  first time they open; the window is created at its final size; control
  moves are batched (`DeferWindowPos`); DLLs needed only later (the shell,
  COM, file dialogs, the TLS stack) are delay-loaded; the working set is
  trimmed after a job and when minimised. `RIVET_GUI_PROBE=<file>` records
  start-up milestones and idle memory. Both measured within the spec's
  budgets on the development machine (numbers in the milestone report).
* **Size:** the torrent engine's dependencies are built with opt-level "s"
  (the spec's "3 for hot paths, s for the rest"); Rivet's own I/O, hashing
  and decompression stay at 3. That keeps the full build's exes near 5 MiB.
* **Testing:** unit tests for the bar renderer, the list model (sort,
  filter, CSV), the picker tree and the slider scales. End-to-end tests run
  `rivet.exe` with `--start --exit-when-done` (it opens without taking the
  keyboard focus): a local archive, HTTP with extraction (snapshot taken
  mid-job), a plain file, error exit codes, and the start-up probe.
  `--snapshot FILE.bmp` captures the window for visual checks.

Known limits and trade-offs:
* `ws2_32.dll` can't be delay-loaded: the standard library and windows-sys
  both import it, and MSVC's delay-load helper faults on the second import
  table for the same DLL.
* Windows' text-input services (needed for IME input) load with the first
  text field and make up a good part of the idle working set; Rivet's own
  private memory at idle is a few MB.
* Pause/Resume uses the engine's resume path: Resume starts the job again
  and continues from the data on disk.
* Moved to (h), as planned there: the job queue, presets, the elevated
  helper for protected folders, installing from a folder, shutdown/sleep
  when done, and verify/repair.

## 5h. Milestone (h), part 1: presets, verify/repair, queue, when done (built)

(h) is built in four parts: 1) this; 2) post-install (uninstall manifest and
Apps & Features entry, shortcuts, PATH, portable mode); 3) auto-throttle,
schedules and the adaptive CPU mode; 4) the elevated helper, ISO/UDF, the
Defender warning and opt-in exclusion, fast preallocation.

* **Presets** (`rivet-core/src/preset.rs`): routes, picks (include/exclude),
  options, profile and limits as a small TOML file (`*.rivet.toml`). A
  hand-written reader and writer for the subset used (strings, numbers,
  booleans, string lists, comments), so no TOML or serde dependency.
  - Unknown keys are errors with the line number, so a typo can't silently
    change a job.
  - Saved limits are only what differs from the profile, so a preset behaves
    the same on another PC.
  - Windows paths are written as literal strings ('...'), so they read
    naturally.
  - CLI: `--preset FILE` is the starting point and every flag still wins;
    `--save-preset FILE`. App: More > Save / Load preset, and `--preset`.
    The app's checkbox picks are tied to one source and aren't saved.
* **Overwrite "newer"**: replace only when the source is newer than the file
  on disk. Archive entries compare their timestamps (2 s of slack for zip's
  coarse times); plain downloads compare the server's `Last-Modified`
  before anything is downloaded; torrents carry no times, so existing files
  are kept. An "ask" policy isn't offered: it would mean a modal question
  per file, which the spec rules out.
* **Verify and repair** (`--verify`, `--repair`; app: More menu):
  - Zips (local or remote): every file is checked against the size and
    CRC-32 in the zip's index. Verifying a remote zip downloads only the
    index; repair fetches only the broken entries.
  - Other archive formats: the archive is streamed and compared byte for
    byte with the files on disk. Repair rewrites a file from its first
    differing byte (the bytes before it are identical) and trims files that
    grew.
  - Torrents: the files are checked in place by librqbit's start-up hashing
    (the torrent is added paused, so the report reflects the disk before
    any download); repair then downloads only the bad pieces. Pieces span
    files, so a file sharing a piece with a damaged neighbour is listed too
    (repair rewrites it with identical bytes). Single-archive torrents
    aren't checked yet (their archive isn't kept by default).
  - Single files: checked against the hash the user gives
    (`--sha256`/`--blake3`/`--crc32`).
  - Verify writes nothing and exits 5 when files are missing or changed.
* **Job queue**: CLI: several sources, or `--queue FILE` (one per line).
  App: "Add to queue" snapshots the source with its options, routes, limits
  and picks; Start runs the queue in order; the Queue tab shows each job's
  status. A job that fails doesn't stop the rest; Pause holds the queue.
* **When done**: sleep or shut down after everything succeeded (CLI
  `--then`, app dropdown, `--then` for scripts). Shut down uses Windows'
  normal path with a 60-second warning (`shutdown /a` cancels it); nothing
  happens after a failure. `RIVET_POWER_DRY_RUN` reports instead (tests).
* **Fixed along the way**: picking files from the middle of a remote zip
  failed ((d) bug): the extractor read the archive's first bytes to
  recognise the format, which are never downloaded when the first entry
  isn't picked. With a zip index the format is known, so it no longer reads
  them. A regression test covers it.
* **Testing**: preset round trips and error messages; "newer" for archives
  and plain downloads; verify/repair for local zips, tar.gz (including a
  file that grew), remote zips (bytes fetched are checked), torrents and
  single files; the CLI queue with `--then` (dry run) and a failing job;
  app end-to-end runs for presets, the queue and verify/repair.

## 5h, part 2: post-install (built)

All opt-in. Without any of these options Rivet writes nothing outside the
destination, as before.

* **Install record** (`rivet-core/src/install.rs`): `<install>\.rivet\install.txt`
  lists every file the install wrote (size and modification time), the
  folders it created, shortcuts, PATH folders and the registry key. It is
  plain text, one entry per line, and is what uninstalling works from.
* **Uninstall** (`--uninstall RECORD`, or Apps & Features):
  - Removes exactly the recorded files; a file whose size or time changed
    since the install (a save game, an edited config) is kept and reported.
  - Removes the shortcuts, the PATH entries, the Apps & Features entry,
    then the folders the install created, if empty.
  - The uninstaller is a copy of the Rivet exe that did the install
    (`.rivet\uninstall.exe`); it can't delete itself while running, so it
    copies itself to the temp folder, runs from there, and that copy
    deletes itself afterwards.
  - From Apps & Features, `rivet.exe` asks once ("Uninstall X?", the user
    started it) and shows the result; `--quiet` (QuietUninstallString)
    shows nothing. rivet-cli prints instead.
* **Apps & Features entry**: per user (`HKCU\...\Uninstall\Rivet-<hash of
  the folder>`), so no admin rights. Name, location, size, icon (the
  shortcut program), no modify/repair buttons.
* **Shortcuts**: Start Menu (the user's Programs folder) and desktop, as
  real `.lnk` files through the shell's `IShellLink` COM interface (called
  through its vtable; windows-sys has no COM wrappers). The program is
  `--shortcut-target`, or the only `.exe` closest to the top of the install
  (with several, Rivet asks the user to choose rather than guess).
* **PATH**: folders of the install added to the user's PATH (`HKCU\Environment`,
  kept as an expandable string), then a settings-change broadcast so new
  terminals see it. Uninstall takes them off again.
* **Portable mode**: refuses shortcuts, PATH, the Apps & Features entry, and
  routes to folders outside the destination, before anything is downloaded.
* **Run after install** (`--run`): only a command the user typed, started
  through `cmd.exe` in the install folder, not waited for. Presets can't
  hold one (an error says so), so a shared preset can never start a program.
* **App**: an "After install" tab (name, shortcut program, Start Menu,
  desktop, Apps & Features, portable, PATH folder, command). Its options are
  part of presets (except the command) and of queued jobs.
* **Testing without touching the system**: `RIVET_POSTINSTALL_SANDBOX=<dir>`
  puts shortcuts in that folder and registry values under
  `HKCU\Software\RivetSandbox` (removed by the tests). The CLI and app tests
  install with every option, change a file, uninstall through the copied
  uninstaller, and check that only the changed file remains and that the
  shortcuts, PATH entry and Apps & Features entry are gone; another test
  checks `--run`.
* **Found along the way**: commands for `cmd.exe` must be passed verbatim
  (`raw_arg`): Rust's quoting for normal programs garbled them, which first
  left the temp uninstaller behind.

## 5h, part 3: automatic rules (built)

All opt-in; with every rule off there is no watcher thread and no cost.

* **Pause** (`rivet-core/src/limits.rs`): a bucket's rate is set to a
  sentinel that parks every taker in 25 ms sleeps until resumed or stopped.
  The unpaused fast path is unchanged (one load and a branch). Parked time
  isn't counted as waiting on a cap. Pausing parks the download, upload and
  disk buckets, which stops HTTP reads, extraction writes and so the
  decoders behind them.
  - The segmented engine's stall watchdog skips paused ticks and restarts
    its clocks on resume, so a long pause never counts as a stall or a
    failed attempt. A server that drops an idle connection during a long
    pause is handled by the normal resume-with-Range retry.
  - Torrents are paused through librqbit (added paused when a rule is
    already active). Torrent storage writes use `take_unpaused`, since they
    run on the library's threads and must not park them.
* **Your limits vs. the rules**: `Limits` keeps the user's own settings
  (`settings()`, what the UI shows and edits) and an `Overlay` from the
  rules; `effective()` is what's in force. A schedule entry replaces the
  user's limits with a profile and/or overrides; auto-throttle tightens them
  (never faster: the lower cap, the lower priority, quiet switches OR-ed);
  the CPU target caps CPU. UI and rule changes are serialised, so neither
  overwrites the other.
* **Readings** (`rivet-platform/src/signals.rs`, all local queries):
  - foreground: `SHQueryUserNotificationState` (exclusive fullscreen,
    presentation mode) plus "the foreground window covers its monitor"
    (borderless games), ignoring the desktop and taskbar and Rivet itself;
    the program name via `QueryFullProcessImageNameW`;
  - battery: `GetSystemPowerStatus`;
  - metered: `INetworkCostManager::GetCost` (COM, raw vtable), every 5 s;
    metered = fixed or variable cost, roaming, or over the data limit;
  - CPU: `GetSystemTimes` minus Rivet's own CPU time = other programs' use;
  - disk: `IOCTL_DISK_PERFORMANCE` on the destination volume (no admin
    rights) for active time. It only counts as "busy" when other programs
    move at least half the bytes (Rivet's own I/O from
    `GetProcessIoCounters`, which errs on the side of "ours"), so Rivet
    never pauses because of its own writes.
  Only what an enabled rule needs is read (no COM or disk handle otherwise).
* **Deciding** (`rivet-core/src/auto.rs`): once a second. Debounced so a
  flicker doesn't toggle the job: a game must be in front 2 s (gone 5 s to
  resume), busy must last 5 s (10 s to clear), battery and metered react at
  once (3 s to clear). The CPU target smooths other programs' use and moves
  the cap in steps of at least 3 points, never below 2%. The first reading
  is applied before the job starts.
* **Schedules**: `[days] HH:MM-HH:MM ACTION`, first match wins; a range that
  ends before it starts covers the evening on the listed days and the
  morning after.
* **CLI and app**: `--auto`, `--game-apps`, `--busy-cpu`, `--busy-disk`,
  `--cpu-target`, `--schedule`; three rows at the bottom of the Limits
  panel. Both show what a rule is doing; presets save the rules.
* **Testing**: `RIVET_AUTO_FAKE=<file>` replaces the readings (and the clock)
  with lines like `battery=1`, `cpu=50`, `now=mon 09:30`, and turns off the
  debounce delays. End-to-end tests pause HTTP past the stall timeout, a
  torrent, and the app, then resume and check the files; the CPU-target test
  measures Rivet's CPU use against what the target leaves.

Known limits:
* "Game" means fullscreen or listed: a windowed game that isn't listed
  isn't detected (Windows has no public "is a game" signal).
* While paused, the server may still fill the socket buffers (a few MB);
  nothing is read or written until resume.
* The busy-disk rule watches the destination volume only.

## 5h, part 4: administrator rights, disc images, Defender, storage (built)

* **Elevated helper** (`rivet-core/src/helper.rs`, `rivet-platform/src/elevate.rs`),
  as approved in 0.4:
  - Used only when a destination (or a route target) can't be written by
    this user, probed by creating and deleting a file, or for the opt-in
    Defender exclusion. Never at start, and not when already elevated.
  - The job is the rivet-cli command line for it (`job_args`: the parsed
    job turned back into options, so the CLI and the app share one path).
    The parent writes it to `%LOCALAPPDATA%\Rivet\jobs`, then starts
    `rivet-cli --worker <file> <sha256>` through `ShellExecuteEx("runas")`
    with no window. The helper reads the file once, checks the hash, parses
    it, and checks every option against an allowlist (`check_args`).
    Nothing that runs a command or reads another file is accepted: `--run`
    (refused up front: "Rivet won't run a command with administrator
    rights"), `--preset` and `--queue` (the parent passes their contents as
    options), `--uninstall`, `--then`. Exact picks and limits travel as
    `--skip` and `--limits` (numbers only).
  - Two one-way pipes (a blocked read on a synchronous two-way pipe holds
    up writes), named `rivet-<128 random bits>`, with a DACL for the current
    user's SID only, `PIPE_REJECT_REMOTE_CLIENTS` and
    `FILE_FLAG_FIRST_PIPE_INSTANCE` (a squatter makes the helper refuse).
    The helper checks the client's process ID against the parent named in
    the job; the parent checks the server's against the process it started.
    If nobody connects within a minute, the helper exits.
  - Helper -> parent: progress snapshots (counters, stage, the byte map as
    fractions, and the helper's own speeds, CPU, RAM and auto-rule state),
    output text (its stdout and stderr, redirected), and the exit code.
    Parent -> helper: stop, cancel, numeric limits. An unknown message
    stops the job. If the parent goes away, the job stops and keeps its
    progress.
  - Post-install steps run in the helper (shortcuts, PATH and the
    uninstall entry are per user, and the elevated token is the same
    user). The app's queue, presets and auto rules work as before; the app
    shows the helper's progress and result.
  - Uninstalling such an install needs administrator rights too: the
    uninstaller asks (UAC) and runs again with `--elevated`, which only
    accepts a record at `<install>\.rivet\install.txt` under Program
    Files or Windows (where only administrators can write it), and only
    removes files inside that install folder.
* **Disc images** (`extract/iso.rs`): ISO 9660 with Joliet, and UDF 1.02
  to 2.60 including the 2.50+ metadata partition. UDF wins when present
  (Windows install images keep files over 4 GB only there). Local images
  are read in any order and unpicked files aren't read. Downloads are read
  front to back: the bytes read while parsing the index are kept (up to
  64 MiB), then files are extracted in disc order, so nothing is stored
  first. An image laid out otherwise gets a clear error suggesting
  `--keep-archive`. Tags are checksummed; depth, entry count, folder size
  and allocation chains are capped; folders are visited once. Tested with
  images made by Windows' own IMAPI2 in each flavour, locally and streamed.
  `.iso` counts as an archive (extracted by default; `--no-extract` keeps
  the image).
* **Defender** (`rivet-platform/src/defender.rs`): real-time scanning is
  detected from the WinDefend service and the policy/passive-mode
  registry values (no admin needed). Installs of 1000+ files get a note.
  The opt-in exclusion (`--defender-exclusion`, or More in the app) runs in
  the helper: the folder (which must be the job's own destination, never a
  drive root) is written to a marker file first, excluded with
  `Add-MpPreference` (system PowerShell, path passed literally), and
  removed after the job. A marker left by a crash is reported at the next
  start, and `--remove-defender-exclusions` (or More) removes it.
* **Storage-aware writing**: the drive type (`IOCTL_STORAGE_QUERY_PROPERTY`
  seek penalty), sector size and file system of each destination.
  - Files of 256 MiB and up on SSDs are written unbuffered
    (`FILE_FLAG_NO_BUFFERING`), so a big install doesn't push other
    programs' data out of the file cache. Every chunk but a file's last is
    a full, aligned 256 KiB buffer; the last is zero-padded to the sector
    size and the file trimmed at close.
  - On a spinning disk, at most 2 writers (closes still overlap antivirus
    scans).
  - Elevated: big part files skip Windows' zero-filling of gaps
    (`SetFileValidData`), which parallel segments writing far ahead would
    otherwise trigger. The resume log tracks every written range, and the
    file is locked to its owner, SYSTEM and administrators until it's
    complete, so an interrupted job can't show old disk contents to others.
  - FAT32 destinations refuse files over 4 GB before anything is written.

Known limits:
* The UAC prompt itself isn't covered by the automated tests (they start
  the helper without it); everything after it is.
* Pausing an elevated job in the app stops it; resuming starts it again
  (and asks again).
* The helper's per-file list isn't relayed: the app's file list shows the
  plan, and the summary comes from the helper.
* `WRITE_THROUGH` isn't used: section 4 flags it as slower on some consumer
  NVMe drives, and unbuffered writes already keep the file cache clear. It
  hasn't been benchmarked here.

## 5i. Installing from a folder (built)

* `extract/folder.rs`: a local folder goes through the same output sink
  as an archive (`extract_file` and `list_file` accept folders), so routes,
  picks, overwrite, verify/repair, rollback, the resume log, limits,
  unbuffered big files, the helper and post-install behave the same.
* The walk is sorted and iterative (depth capped), and doesn't follow
  links: anything with a reparse point (symbolic links, junctions) is
  skipped with a warning, since it could point outside the folder or back
  into it. A top-level `.rivet` (an earlier install's record and
  uninstaller) is skipped.
* Refused up front: a destination or route target that is the source or
  inside it (resolved through existing ancestors, case-insensitively).
* A file whose size changes while it's copied fails the job ("changed
  while it was being copied") rather than installing a torn copy.
* The app: typing or pasting a folder path, or dropping a folder on the
  Source row (the rest of the window still takes a folder as the
  destination). The Browse button stays a file picker.

## 5j. 7z straight from the server (built)

* A 7z keeps its index at the end. On a server with byte ranges, the
  download is read like a file (`RangedReader` in `download.rs`) and handed
  to the 7z decoder, which reads the index from the end and then the
  folders in order. The archive is never stored and extraction runs while
  it downloads. The preview and the component picker get the remote 7z's
  file list the same way (only the index is fetched).
* Ranges are bounded: 64 KiB after a jump (what the server already sent is
  abandoned on a jump), growing 4x per range while reading continues in
  order, up to 64 MiB. The last 2 MiB read are kept, because the decoder
  steps back a little and buffered readers drop their contents on every
  seek. Measured on the test server: 0.1% more bytes sent than the
  archive's size, compared with 48% before the cache.
* Retries reconnect where reading is (with backoff, up to the retry
  limit); If-Range turns a file changed on the server into a clear error.
  The download cap and stop requests apply; the resume log skips finished
  files on a re-run (the archive is read again).
* Without ranges, or with a whole-archive hash (which needs every byte in
  order), the 7z is downloaded first, as before.
* One connection: a 7z's solid folders decode in order, so parallel
  segments wouldn't speed up extraction.
* Found along the way (all downloads): `Retry-After` replaced the backoff,
  so a busy server answering 503 with `Retry-After: 0` got retried
  instantly and the job could give up within milliseconds (a flaky
  connection-limit test showed it). Retry-After is now a lower bound on
  the backoff, and retries after 429/503 wait at least 250 ms per attempt.

## 5k. HTTP/2 (built)

* Its own small codec crate, `rivet-h2` (no dependencies): frame headers
  and HPACK. The Huffman code and static table are generated from the
  RFC 7541 text, and the decoder passes all of the RFC's Appendix C
  examples (with and without Huffman coding, including the dynamic-table
  evictions). The `h2` crate wasn't used: it needs an async runtime, which
  the lite build doesn't have, and it would have pushed the full build
  past its size budget.
* The client lives in `http.rs`'s connection, next to HTTP/1.1, with the
  same interface, so the engine (segments, retries, ranges, streaming
  extraction, the ranged 7z reader) didn't change. One request at a time
  per connection: parallel segments use separate connections either way,
  so multiplexing wouldn't speed anything up.
  - Sends the preface and settings (push off, 8 MiB stream window,
    16 MiB connection window, 1 MiB frames) and replenishes the windows
    as data is read.
  - Reads DATA straight into the caller's buffers, with no extra copy.
  - Answers PING and SETTINGS, honours GOAWAY and RST_STREAM, and decodes
    every header block (also other streams' and trailers), so the HPACK
    state stays in step.
  - Checks Content-Length against what arrived.
  - Requests are encoded as literals without indexing, so the server's
    table never changes.
* When it's used: HTTP/1.1 stays the default. HTTP/2 is offered in the TLS
  handshake (ALPN) with `--http2`, or after a server turns HTTP/1.1 down:
  a handshake that fails because no offered protocol fits, or a 505 / 426
  "upgrade to h2" answer. That host then gets HTTP/2 for the rest of the
  run ("<host> only speaks HTTP/2: using it"). Each host that is spoken
  to in HTTP/2 is noted once ("HTTP/2 with <host>").
* Tests: the test server got an HTTP/2 mode (cleartext, prior knowledge;
  its response logic is now shared with HTTP/1.1), honouring the client's
  flow-control windows. Covered: parallel segments, one 20 MB stream
  (needs the window updates), dropped connections, a redirect and a zip
  index fetch reusing a connection, errors. Checked by hand once against
  a public HTTPS server: HTTP/2 negotiated through SChannel, and the file
  matched a separate download byte for byte.
* Not covered by automated tests: the fallback from HTTP/1.1 (no server
  that refuses HTTP/1.1 was available to try).

## 5l. Web seeds (built)

* librqbit doesn't implement BEP 19, so Rivet does it around it, without
  patching it: the `url-list` (a string or a list) is read from the
  .torrent with a minimal bencode walk, and `ws=` from magnet links.
  Only http(s) URLs; their hosts are shown in the plan like trackers.
* Mirror first, swarm second: each selected file is fetched with Rivet's
  own HTTP engine (parallel segments, retries, limits) into the exact path
  the torrent storage uses for it (`<file>.rivet-part`, or the scratch
  file of an archive being extracted). The torrent engine then starts,
  checks every piece against the torrent's hashes (as it does when
  resuming), and downloads only what's missing or wrong from peers. A
  mirror with a different version can't spoil the install: its bad pieces
  fail the check and are replaced.
* URL mapping per BEP 19: a URL ending in `/` is a folder holding the
  torrent by name (and, for multi-file torrents, its paths, each segment
  percent-encoded); without it, a single-file torrent's URL is the file.
* A mirror that fails a file (an error, or the wrong size) is dropped
  with a note ("web seed X didn't work for ...; using peers for the
  rest") and its partial file removed; the next mirror is tried, then the
  peers.
* Files and folders the mirror created count as the job's own, so a
  cancel removes them like anything else the torrent wrote.
* Not done: mirror and peers at the same time. The torrent engine has no
  way to take pieces from outside, so it would mean patching it; with a
  working mirror the swarm usually has little left to do.
* Off with `--no-web-seeds`; not used when verifying or repairing.

## 6. Build environment
* Rust stable, `x86_64-pc-windows-msvc` target, with Visual Studio 2022 Build
  Tools (C++ x64 workload) for the linker and the C parts of the hash crates.
* Windows Smart App Control blocks the unsigned executables Cargo produces.
  Develop with it off, or in a VM. Shipped binaries must be code-signed.
