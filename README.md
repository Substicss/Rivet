# Rivet

A small, fast, native downloader and installer for Windows. It takes a link,
or several mirrors of the same file, downloads over parallel connections, and
extracts archives **while they download**, straight into the destination
with no temporary archive. It resumes after crashes and reboots and verifies
everything as it goes. There is no browser engine and no runtime, just two
small static executables.

> **Status: milestone (h) complete.** HTTP(S) downloads with resume,
> parallel segments and mirrors; streaming extraction of zip, tar,
> tar.gz/xz/zst, .gz/.xz/.zst and 7z; routing rules and a component picker;
> resource limits and profiles; torrents and magnet links with file
> selection (full build); the native GUI; presets, verify and repair, a job
> queue, sleep/shut down when done, post-install (uninstall entry,
> shortcuts, PATH, portable mode), and automatic rules (pause or slow down
> for games, battery, metered networks or a busy PC; schedules; a system CPU
> target), installing into folders that need administrator rights (an
> elevated helper, asked for only then), disc images (ISO 9660 / Joliet /
> UDF), Defender awareness with an opt-in temporary exclusion, and
> storage-aware writing, and HTTP/2 for servers that require it (`--http2`
> prefers it). See [DESIGN.md](DESIGN.md).

## Executables

| file | what | lite build | full build |
|---|---|---|---|
| `rivet.exe` | the app (GUI) | about 2.3 MiB | about 5.8 MiB |
| `rivet-cli.exe` | console / silent / scripted use | about 2.2 MiB | about 5.7 MiB |

The **lite** build does HTTP(S) and archives. The **full** build adds
BitTorrent and magnet links (through [librqbit](https://github.com/ikatson/rqbit)).

Both are statically linked against the C runtime and depend only on Windows
system DLLs.

## The app (rivet.exe)

Paste a link (or a magnet link, a `.torrent`, an archive path), or drop a
file on the window or the exe. Rivet looks it up and shows the host first,
in plain sight, with whether the connection is encrypted; then the size,
whether it can resume, and the free space on the target drive. Choose where
to install and press **Start**.

* **The file process bar** isn't a plain progress bar: every file is a
  block, as wide as its size, that fills and changes colour as it moves
  through download, extract, write and done. A single big file is shown as
  chunks (arrived, on disk, verified). While an archive streams in, a thin
  band along the top shows which parts have arrived, one stripe per
  connection.
* **Details** lists every file (smooth with hundreds of thousands): name,
  size, where it goes, its stage and its speed. Click a column to sort, type
  to filter. After the job the list is the install report; **Export CSV**
  saves it and **Open folder** opens the destination.
* **Pick files** is a folder tree with checkboxes: unchecked files aren't
  installed, and in a torrent they aren't downloaded either.
* **Routes & layout** takes one rule per line (`*.pak -> E:\Bulk`) and
  shows live what lands where, per folder and per drive, with space checks.
* **Limits** has a slider, a number field and a live meter for download,
  upload, disk, CPU, RAM, threads and connections, plus the profiles. Every
  change applies to the running job within a second, and the status line
  says when a limit is the bottleneck. Below them are the automatic rules
  (see "Automatic rules").
* Follows the system's dark or light mode. Keyboard: Enter looks up or
  starts, Tab moves between fields, Alt plus the underlined letter presses
  a button. No pop-ups: problems appear in the status line with what to do.
* A link on the clipboard at start is filled in, but nothing is contacted
  until you press Enter.
* **Pause** keeps what's downloaded (**Resume** continues); **Cancel**
  removes everything the job wrote. Closing the window pauses first.
* **Add to queue** puts the looked-up source, with its options, routes,
  limits and picks, in the queue; **Start** then runs the queue in order
  (the **Queue** tab shows each job). **When done** can put the PC to sleep
  or shut it down once everything succeeded.
* **More** saves and loads presets, and verifies or repairs an existing
  install (see below).

For scripts: `rivet.exe <source> --dest <folder> --start --exit-when-done`
runs a job and exits with the same codes as rivet-cli (the window doesn't
take the keyboard focus). `--preset FILE`, `--queue FILE`,
`--then sleep|shutdown`, `--verify` and `--repair` work there too.

## Presets, verify and repair, queues

* **Presets** save routes, picks, options and limits as a small text file:

  ```bash
  rivet-cli --profile quiet --limit-down 20M --route "*.pak -> E:\Bulk" --save-preset game.rivet.toml
  ```

  ```bash
  rivet-cli https://example.com/game.zip --dest D:\Games\Game --preset game.rivet.toml
  ```

  Flags on the command line override the preset. The file is plain TOML
  (`limit_down = "20M"`, `routes = ['*.pak -> E:\Bulk']`), and a typo is
  reported with its line number. Only limits that differ from the profile
  are saved, so a preset behaves the same on another PC.
* **Verify and repair** check an existing install against its source:

  ```bash
  rivet-cli https://example.com/game.zip --dest D:\Games\Game --verify
  ```

  ```bash
  rivet-cli https://example.com/game.zip --dest D:\Games\Game --repair
  ```

  `--verify` lists missing and changed files, writes nothing, and exits 5 if
  there are any. `--repair` fixes only those. For zips the check uses the
  CRCs in the zip's index, so verifying a remote zip downloads almost
  nothing and repair fetches only the broken files. Torrents are re-hashed
  in place and only bad pieces are downloaded. A single file needs its hash
  (`--sha256` etc.).
* **Queue**: give several sources, or `--queue list.txt` (one per line), to
  run them one after another with the same options. A failed job doesn't
  stop the rest.
* **When done**: `--then sleep` or `--then shutdown` after everything
  succeeded. Shutting down gives a 60-second warning; `shutdown /a` cancels
  it.
* `--overwrite newer` replaces a file only if the source is newer (archive
  timestamps, or the server's Last-Modified for a plain download).

## After install (optional)

Nothing outside the install folder changes unless you ask for it:

```bash
rivet-cli https://example.com/game.zip --dest D:\Games\Game --start-menu --desktop --uninstall-entry --add-to-path bin
```

* `--start-menu`, `--desktop`: shortcuts to the program (the only `.exe` at
  the top of the install, or `--shortcut-target bin\game.exe`), named after
  the download or `--name`.
* `--add-to-path DIR`: adds a folder of the install to your PATH (new
  terminals see it).
* `--uninstall-entry`: an entry in Settings > Apps (Apps & Features), per
  user, no admin needed. Uninstalling removes exactly the files the install
  wrote, its shortcuts and PATH entries, and keeps files that changed since
  (saves, settings). `rivet-cli --uninstall <folder>\.rivet\install.txt`
  does the same from a terminal.
* `--portable`: write nothing outside the install folder (refuses the
  options above and routes to other folders).
* `--run "COMMAND"`: run a command of yours in the install folder
  afterwards. Rivet never starts anything you didn't type; presets can't
  hold a command.

In the app, the same options are on the **After install** tab.

## Automatic rules (optional)

All off unless you turn them on. A rule never changes what gets installed:
the job only pauses or runs slower, and resumes or speeds up again by
itself.

```bash
rivet-cli https://example.com/game.zip --auto game=pause,battery=quiet,busy=background
rivet-cli https://example.com/game.zip --schedule "mon-fri 09:00-17:00 download=5M" --schedule "22:00-07:00 max"
rivet-cli https://example.com/game.zip --cpu-target 60
```

* `--auto`: what to do (`pause`, `quiet` or `background`) when
  - `game`: a fullscreen app or game is in front (or a program listed with
    `--game-apps a.exe,b.exe`, even windowed);
  - `battery`: the PC runs on battery;
  - `metered`: the connection is set as metered (or is roaming / over its
    data limit);
  - `busy`: other programs use 80% of the CPU (`--busy-cpu`), or keep the
    destination disk 90% busy (`--busy-disk`).

  A bare name pauses. Short flickers are ignored (a game must be in front
  for 2 s; a busy PC must stay busy for 5 s).
* `--schedule "[days] HH:MM-HH:MM ACTION"`: different limits by time and
  day. ACTION is `pause`, a profile, and/or limits such as `download=5M`,
  `upload=1M`, `disk=20M`, `cpu=30`, `connections=4`. Days: `mon-fri`,
  `sat,sun`, `weekends`, `daily`. A range that ends before it starts runs
  past midnight. The first matching entry wins.
* `--cpu-target 60`: keep the whole system's CPU use under 60%, giving
  Rivet whatever the other programs leave (never less than 2%, so it
  slows down but doesn't stop).

The progress line says what a rule is doing (`auto: paused: on battery`).
In the app the rules are at the bottom of the **Limits** panel, and the
status line shows "Paused: on battery (resumes by itself)". Presets save
them. Your own limits stay as you set them; the rules work on top of them.

## Installing from a folder

A folder works as a source too: `rivet-cli "D:\Setup\Game" --dest "C:\Games\Game"`,
or drop the folder on the app's Source row (dropped anywhere else, a folder
is the destination). Routes, picks, overwrite policies, verify and repair,
limits, the elevated helper and post-install all work as for an archive.
Links inside the folder (symbolic links, junctions) aren't followed, an
earlier Rivet install's `.rivet` records aren't copied, and installing a
folder into itself is refused.

## Administrator rights, Defender, disc images

* **Protected folders** (e.g. `C:\Program Files\App`): Rivet never runs as
  administrator by itself. When a destination needs it, Windows asks (UAC)
  as the job starts, and a helper runs only that job, with no window. You
  see its progress and output as usual. It won't run a command (`--run`) with
  administrator rights. Uninstalling such an install asks again.
* **Microsoft Defender** scans every file an install creates, which
  dominates installs with many small files. Rivet says so for big installs.
  `--defender-exclusion` (More in the app) turns scanning off for the
  destination during that install only: Windows asks for administrator
  rights, and the exclusion is removed afterwards. If Rivet is stopped
  hard in between, it tells you next time;
  `rivet-cli --remove-defender-exclusions` removes it.
* **Disc images** (`.iso`): ISO 9660, Joliet and UDF (including Windows
  install images with files over 4 GB). Extracted like any archive, also
  while downloading. `--no-extract` keeps the `.iso` file.
* **Big files** (256 MB and up) on SSDs are written around the Windows file
  cache, so a large install doesn't slow other programs down. A FAT32 drive
  is refused up front for files over 4 GB.

## Usage (rivet-cli)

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
rivet-cli https://example.com/game.tar.zst --dest D:\Games\Game --keep-archive
```

```bash
rivet-cli C:\Downloads\package.7z --dest C:\Apps\Package
```

```bash
rivet-cli https://example.com/game.zip --dest C:\Games\Game --route "assets/** -> D:\Fast\Game\assets" --route "*.pak -> E:\Bulk\Game" --link --dry-run
```

```bash
rivet-cli https://example.com/sdk.zip --dest C:\SDK --include "bin/**;include/**" --exclude "*.pdb"
```

```bash
rivet-cli https://example.com/game.tar.zst --dest D:\Games\Game --profile background --limit-down 10M
```

```bash
rivet-cli https://example.com/big.iso --dest D:\Downloads --dry-run
```

Full build only:

```bash
rivet-cli "magnet:?xt=urn:btih:..." --dest D:\Downloads
```

```bash
rivet-cli D:\game.torrent --dest D:\Games --include "*.exe;*.dll;data/**" --route "*.pak -> E:\Bulk" --dry-run
```

* **Extract while downloading.** Links ending in .zip, .tar, .tar.gz/.tgz,
  .tar.xz/.txz, .tar.zst, .gz, .xz, .zst or .7z are extracted into `--dest`
  as the bytes arrive (`-x` forces extraction, `--no-extract` saves the file
  as-is). Parallel connections stay inside a read-ahead window, 16 MiB by
  default (`--window`), so out-of-order data never needs more RAM than that,
  and nothing touches the disk except the extracted files. For zips on servers
  with byte ranges, the zip index is read first, so every file's size and CRC
  are known up front, along with space and overwrite conflicts. `--keep-archive`
  also saves the archive and extracts from it as it grows. 7z keeps its index
  at the end: on servers that send parts of a file (most do), Rivet reads the
  index first and then the data in order, so the 7z is never stored either;
  otherwise (or with a whole-archive `--sha256`) it's downloaded first. A local archive
  path in place of a link just extracts it.
* **Safe extraction.** Entries that would land outside the destination
  (`../`, absolute paths, drive letters, `:` streams) stop the job. Reserved
  names (CON, NUL and so on) are renamed with a warning. Two entries that differ
  only in case are an error. Symlinks and devices are skipped. zip CRCs, xz
  and zstd checksums, and tar header checksums are checked. A damaged archive
  stops the download and removes everything extracted. Existing files follow
  `--overwrite`, and with `replace` the originals stay in place until the
  whole job has succeeded.
* **Routing.** `--route "PATTERNS -> FOLDER"` sends matching files
  elsewhere, for example `"*.exe;*.dll -> C:\Program Files\App"`. You can
  give several routes, and the first match wins. Patterns are
  case-insensitive globs (`*`, `**`, `?`, `[a-z]`). A pattern without `/`
  matches a name at any depth, and matching a folder covers its contents.
  The pattern's literal folder prefix is stripped: with
  `assets/** -> D:\A`, the entry `assets/tex/a.png` lands at
  `D:\A\tex\a.png`. Relative targets are relative to `--dest`. `--link`
  creates a directory junction in `--dest` for each `dir/**` route, so the
  application still sees one folder. Junctions work across local drives and
  need no admin rights.
* **Component picker.** `--include` and `--exclude` (`;`-separated,
  repeatable) choose what gets installed. For zips on servers that support
  byte ranges, excluded files **aren't downloaded at all**. Only the selected
  entries' byte ranges are fetched, unless a whole-archive hash was
  requested.
* **Preview.** With extraction, `--dry-run` shows the layout: files and bytes
  per target folder, junctions, excluded files, and each drive's
  requirement against its free space (exit code 4 if one doesn't fit). It
  also flags targets that probably need administrator rights. `--list` adds
  where every single file goes. The preview works for local archives of
  every format and for remote zips; for other remote formats the layout
  appears once the download starts. The same per-drive check runs before
  any file is written.
* **Resource limits.** Every limit is optional and can be changed while a
  job runs. Typing a command such as `down 5M`, `disk 20M`, `cpu 30`,
  `ram 32M`, `connections 4` or `off` and pressing Enter takes effect within
  about a second.
  - **Network:** `--limit-down` (total) and `--limit-conn` (per connection).
    Token buckets shared by every connection; reads are paced in ~50 ms steps
    so the cap is smooth.
  - **Disk:** `--limit-disk` caps writes (downloads and extraction).
    `--io-low` gives every written file low I/O priority.
  - **CPU:** `--cpu` is a hard cap as a percentage of the whole machine,
    enforced by a Windows Job Object. Rivet also lowers its own thread count
    to fit the cap instead of relying on the OS alone. `--threads` caps worker
    threads directly. `--cores 8-15`, `--cores !0-1` (all but) picks CPUs
    through CPU Sets. `--eco` turns on EcoQoS.
  - **RAM:** `--ram` caps the I/O buffer memory. The pipeline adapts (smaller
    buffers, a smaller read-ahead window, fewer connections) instead of
    failing, including when the cap is lowered mid-job.
  - **Priority:** `--priority idle|low|normal|high`, and `--background` for
    Windows background mode (lower CPU, I/O and memory priority together).
  - **Profiles:**
    - `max`: no caps, all cores, high priority.
    - `balanced` (the default): about 75% of cores, normal priority, a 64 MiB
      buffer budget.
    - `quiet`: capped network, disk and CPU; below-normal priority; EcoQoS.
    - `background`: minimal footprint, for running while gaming or working.

    Any flag overrides the profile.
  - The progress line shows the app's own RAM and what is currently holding
    the job back (`[limited by download cap]`, `disk cap`, `CPU cap` or
    `extraction speed`). Limits only slow a job down; they never change what
    is written.
* **Torrents and magnet links** (full build). A magnet link, a `.torrent`
  file or URL, or a bare info hash works in place of a link.
  - The plan, printed before anything is downloaded (and the whole output
    of `--dry-run`): the torrent's files, where each one goes, how much
    lands on each drive, which DHT bootstrap hosts and trackers will be
    contacted, and whether incoming connections are accepted.
  - `--include` / `--exclude` / `--route` / `--link` work on the torrent's
    files, and only the picked files are downloaded. Pieces shared with a
    file you didn't pick are kept in `.rivet` and deleted at the end, so no
    stray partial files appear. A multi-file torrent goes into
    `dest\<torrent name>`.
  - Files are written straight to their destination as `.rivet-part` and
    renamed when complete. Ctrl+C keeps them; the next run re-checks them
    and fetches only what's missing.
  - A torrent that is one archive (zip, tar.*, .gz/.xz/.zst) is extracted
    while it downloads, and the archive isn't kept unless `--keep-archive`.
    The picker and routes then apply to what's inside it. 7z is extracted
    once complete.
  - Network footprint: `--no-dht`, `--no-trackers` and `--peer HOST:PORT`
    choose where peers come from. Nothing is saved between runs (no DHT
    table, no session). Local peer discovery and UPnP are off. Rivet doesn't
    listen for incoming connections unless `--listen-port` is given. With
    the DHT on, Windows may ask once about the firewall.
  - `--limit-up` caps uploads (live: `up 1M`). `--seed` keeps uploading
    after the download until Ctrl+C; `--seed-ratio 1.5` or `--seed-time 30`
    (minutes) stops it earlier.
  - Torrent HTTPS (trackers, `.torrent` links) also uses Windows' TLS, so
    certificates are checked by Windows here too.
  - Web seeds (BEP 19: HTTP mirrors the torrent lists, also `ws=` in
    magnet links) are used first: files come from the mirror at full HTTP
    speed, then the torrent's hashes check every piece and peers fill in
    anything missing or wrong, so a bad mirror can't spoil the install. The
    plan shows the mirror hosts; `--no-web-seeds` skips them.
* **Resuming an extraction.** Ctrl+C keeps the files finished so far. The
  next run skips them, as long as the archive on the server is unchanged
  (same size and ETag). The archive itself is downloaded again unless
  `--keep-archive` was used.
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
* `--overwrite fail|skip|replace|newer` (default `fail`).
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
cargo xtask dist --full
```

This builds the full (torrent) build into `dist\full\` (budget 6 MiB). It
uses its own target folder, `target\full`, so the two builds don't overwrite
each other. The torrent engine's dependencies are optimised for size
(opt-level "s"); Rivet's own I/O, hashing and decompression stay at full
speed.

```bash
cargo test --workspace
```

This runs 272 tests (294 with
`--features rivet-cli/torrent,rivet-core/torrent,rivet-gui/torrent` for the
full build), most against a local HTTP server that can drop
connections, stall, throttle each connection, limit concurrent connections,
redirect, return error statuses, and swap the file mid-download. Areas covered:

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
* every archive format round-tripped (including ZIP64, data descriptors,
  self-extractor prefixes, pax and GNU long names), plus truncated,
  corrupted and hostile archives (zip-slip, ADS, encrypted entries)
* extracting while downloading through a tiny window over parallel
  connections, stopping the download early on a damaged archive, resuming
  after a stop, a changed archive on resume, and wrong archive hashes
* routing to several folders and drives, junctions, include/exclude
  (local, streamed tar.gz, and remote zips where excluded entries are never
  fetched), two entries routed onto one path, rollback across every target
  folder, per-drive space checks, and the layout preview
* resource limits: download, per-connection and disk caps held within 10%,
  a cap raised mid-job taking effect within a second, RAM caps bounding
  buffers (also lowered mid-stream with 6 connections, without deadlock),
  live connection caps, and, in separate processes, the Job Object CPU cap
  and core selection
* a CLI test that force-kills `rivet-cli.exe` mid-download and checks the
  resume
* torrents (full build), against a seeder on 127.0.0.1 with DHT, trackers
  and local discovery off: multi-file, magnet and `.torrent` sources,
  selection without stray files, routes, zip and tar.gz extracted while
  downloading, 7z after completion, the download cap, cancel rollback,
  interrupt and resume, overwrite policies, seeding, and a CLI run
* the GUI: the process bar renderer, the file list (sort, filter, CSV), the
  checkbox tree and the limit sliders; and end-to-end runs of `rivet.exe`
  (local archive, HTTP with extraction, a plain file, error exit codes, and
  a start-up time and idle-memory probe), with window snapshots
* presets (round trips, errors with line numbers, flags overriding them),
  `--overwrite newer`, verify and repair for local zips, tar.gz, remote zips
  (checking the bytes fetched), torrents and single files, the queue, and
  sleep/shut down when done (as a dry run), in the CLI and the app
* post-install in a sandbox (shortcuts, PATH and the Apps & Features entry
  redirected to a test folder and registry key): install with every option,
  uninstall through the copied uninstaller, and check only changed files
  remain; `--run`; portable mode refusing outside writes
* automatic rules, with the system readings replaced by a test file: a
  pause longer than the stall timeout that resumes and finishes intact (HTTP,
  torrent and the app), schedules switching between pause and limits, the
  CPU target holding measured CPU use to what is left, debouncing, schedule
  parsing and matching past midnight, and the real Windows readings
  (fullscreen, battery, metered, CPU and disk counters)
* the elevated helper, started without the UAC prompt but otherwise for
  real (job file, hash, pipes, process checks): downloads, archives with
  picks and routes, exit codes, from the CLI and the app; refusing `--run`,
  other options and tampered job files; pipe squatting; the protocol and
  the elevated-uninstall rules
* web seeds: a torrent delivered by its mirror alone, a mirror sending a
  wrong byte (fixed from a peer by the hash check), a mirror without the
  files, and turning them off
* HTTP/2 against the test server's HTTP/2 mode: parallel segments, one
  long stream that needs flow-control window updates, dropped connections,
  connection reuse (redirects, zip index), errors; and the HPACK decoder
  against every example in RFC 7541
* 7z straight from the server: index read from the end by a range, nothing
  stored, bytes sent within 25% of the archive's size, dropped connections,
  picks and the up-front file list, and the download-first fallbacks (no
  ranges, whole-archive hash)
* installing from a folder: copy with times, empty folders and progress,
  picks and routes, verify and repair, overwrite policies, links and old
  records skipped, and copies into the folder itself refused
* disc images built by Windows' own IMAPI2 (ISO 9660, Joliet, UDF 1.02,
  2.01 and 2.50), extracted locally and streamed, with picks, verify, and
  cut-short or corrupted images
* unbuffered writing of big files (padded last chunk, trimmed), drive and
  file-system detection, FAT32's 4 GB limit, and Defender detection

**Smart App Control:** with SAC on, Windows blocks the unsigned executables
Cargo produces (build scripts and test binaries) with "os error 4551". Build on
a machine or VM where SAC is off.

**Releases are unsigned.** On first run Windows shows "Windows protected your
PC": click **More info**, then **Run anyway**. PCs with Smart App Control on
block unsigned programs outright; there, Rivet only runs with SAC turned off
(Windows Security > App & browser control). Signing would need a publicly
trusted certificate; a self-signed one doesn't help.

## Distributing on itch.io

```bash
cargo xtask package
```

(`cargo xtask package --full` packages the full build as
`rivet-<version>-full-windows-x64`.)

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

The `:windows` channel name tells itch.io it's a Windows build. The exes are
unsigned, so mention the "More info > Run anyway" step on the itch.io page
(see above).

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
                         pipeline, resume, verify, streaming extraction
crates/rivet-platform    Windows layer: abortable TCP, TLS (SChannel),
                         storage, process stats
crates/rivet-cli         rivet-cli.exe
crates/rivet-gui         rivet.exe
crates/rivet-testserver  local HTTP server with fault injection (tests/bench)
xtask                    cargo xtask dist / package (release, size budget, itch.io)
bench/bench.ps1          time-to-on-disk benchmark
```
