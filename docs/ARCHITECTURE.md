# vicaya Architecture

vicaya (विचय) is a macOS-native filesystem search tool that provides instant
search-as-you-type results using a trigram-based inverted index, achieving
sub-20ms query latency over millions of files.

```
┌──────────────────────────────────────────────────────────────────────┐
│                        vicaya System Overview                        │
│                                                                      │
│  ┌───────────┐  ┌───────────┐     ┌──────────────────────────────┐  │
│  │  vicaya    │  │ vicaya-tui│     │        vicaya-daemon         │  │
│  │  (CLI)     │  │  (TUI)   │     │                              │  │
│  └─────┬─────┘  └─────┬─────┘     │  ┌────────┐  ┌───────────┐  │  │
│        │               │           │  │Watcher │  │Reconcile  │  │  │
│        │    Unix Socket IPC        │  │Thread  │  │Thread     │  │  │
│        └───────┬───────┘           │  └───┬────┘  └─────┬─────┘  │  │
│                │                   │      │             │         │  │
│                ▼                   │      ▼             ▼         │  │
│         ┌─────────────┐           │  ┌──────────────────────┐    │  │
│         │  IPC Server │◄──────────┤  │Arc<RwLock<DaemonState>>│   │  │
│         │ (main thread)│          │  └──────────┬───────────┘    │  │
│         └─────────────┘           │             │                │  │
│                                   │             ▼                │  │
│                                   │  ┌──────────────────────┐    │  │
│                                   │  │   IndexSnapshot       │    │  │
│                                   │  │  ┌────────────────┐  │    │  │
│                                   │  │  │  FileTable      │  │    │  │
│                                   │  │  │  StringArena    │  │    │  │
│                                   │  │  │  TrigramIndex   │  │    │  │
│                                   │  │  └────────────────┘  │    │  │
│                                   │  └──────────────────────┘    │  │
│                                   └──────────────────────────────┘  │
│                                                                      │
│  ┌───────────┐  ┌───────────┐  ┌─────────────┐                     │
│  │vicaya-core│  │vicaya-index│  │vicaya-scanner│                    │
│  │(shared)   │  │(index lib) │  │(fs walker)   │                    │
│  └───────────┘  └───────────┘  └─────────────┘                     │
│  ┌─────────────┐                                                    │
│  │vicaya-watcher│                                                   │
│  │(FSEvents)    │                                                   │
│  └─────────────┘                                                    │
└──────────────────────────────────────────────────────────────────────┘
```

---

## Table of Contents

- [Crate Overview](#crate-overview)
- [Crate Dependencies](#crate-dependencies)
- [Data Flow](#data-flow)
- [Index Structures](#index-structures)
- [Query Engine](#query-engine)
- [Daemon Architecture](#daemon-architecture)
- [Filesystem Event Handling](#filesystem-event-handling)
- [TUI Architecture](#tui-architecture)
- [Design Decisions](#design-decisions)
- [Performance Characteristics](#performance-characteristics)
- [Keeping This Doc Updated](#keeping-this-doc-updated)

---

## Crate Overview

| Crate | Purpose | Binary? |
|---|---|---|
| `vicaya-core` | Config, logging, error types, IPC protocol, path utilities, filter rules, content-search engine selection | No (lib) |
| `vicaya-index` | FileTable, StringArena, TrigramIndex, QueryEngine, AbbreviationMatcher | No (lib) |
| `vicaya-scanner` | Filesystem walker (walkdir/rayon), builds `IndexSnapshot` | No (lib) |
| `vicaya-watcher` | FSEvents wrapper (notify crate), emits `IndexUpdate` events | No (lib) |
| `vicaya-daemon` | Background service: loads index, handles IPC, applies live updates | Yes |
| `vicaya-cli` | CLI binary (`vicaya`): search, grep, rebuild, daemon control, metrics | Yes |
| `vicaya-tui` | Terminal UI (`vicaya-tui`): streaming search/content drishtis with preview pane | Yes |

## Crate Dependencies

```
vicaya-cli ──────┬──► vicaya-core
                 ├──► vicaya-index
                 └──► vicaya-scanner ──┬──► vicaya-core
                                       └──► vicaya-index

vicaya-tui ──────┬──► vicaya-core
                 └──► vicaya-index

vicaya-daemon ───┬──► vicaya-core
                 ├──► vicaya-index
                 ├──► vicaya-scanner
                 └──► vicaya-watcher ──┬──► vicaya-core
                                       └──► vicaya-index

vicaya-index ────┬──► vicaya-core

vicaya-core ─────┘  (leaf dependency — no workspace deps)
```

---

## Data Flow

### Startup Sequence

1. Claim the state-directory lock, load configuration and claim the snapshot
   directory lock. Subscribe to file events before reading or building the
   snapshot.
2. Validate the snapshot header and checksum. Bind the socket with the loaded
   cache, or with an empty state marked as initializing if the cache is missing,
   damaged or incompatible.
3. Scan immediately. Status and shutdown respond during the scan. The starting
   CLI prints any recovery notice as soon as status is available and waits for
   the first index before searching. On restart with a valid cache, queries
   can use it while reconciliation catches up.

### Query Execution Flow

```
Client                    Daemon                      Index
  │                         │                           │
  │  Request::Search        │                           │
  │ ────────────────────►   │                           │
  │  (JSON over Unix sock)  │                           │
  │                         │  state.read()             │
  │                         │──────────────►            │
  │                         │                           │
  │                         │  QueryEngine::search()    │
  │                         │──────────────────────────►│
  │                         │                           │
  │                         │  Extract trigrams          │
  │                         │  Intersect posting lists   │
  │                         │  Score & rank candidates   │
  │                         │                           │
  │                         │  Vec<SearchResult>         │
  │                         │◄──────────────────────────│
  │                         │  Apply bounded Smriti      │
  │                         │  frecency boost            │
  │                         │                           │
  │                         │                           │
  │  Response::SearchResults│                           │
  │ ◄────────────────────── │                           │
```

### Live Update Flow

1. The watcher batches notifications and filters internal state paths.
2. The daemon coalesces dirty paths and subtrees. The scanner walks only the
   selected branches using the same ignore rules as a full scan.
3. The daemon removes missing paths and upserts current entries in short write
   batches. Search continues while the scanner reads the filesystem.
4. During a rebuild, the daemon also queues dirty paths for the replacement
   state. Ordinary updates write no index data to disk.

---

## Index Structures

### StringArena

A contiguous byte buffer storing all file paths. Strings are accessed via
`(offset, length)` pairs, providing zero-copy lookups with minimal overhead.

```
StringArena.data: Vec<u8>
┌───────────────────────────────────────────────────────────┐
│ /Users/a/foo.rs\0/Users/a/bar.rs\0/Users/b/baz.txt\0... │
└───────────────────────────────────────────────────────────┘
  ▲ offset=0, len=16   ▲ offset=17, len=16
```

Each file stores two arena references: one for the full path and one for the
basename. This avoids redundant string allocations and keeps all path data
cache-friendly.

### FileTable

A dense `Vec<FileMeta>` indexed by `FileId(u32)`, supporting up to ~4.2 billion
entries.

```rust
struct FileMeta {
    path_offset: usize,   // Full path in StringArena
    path_len: usize,
    name_offset: usize,   // Basename in StringArena
    name_len: usize,
    size: u64,            // File size in bytes
    mtime: i64,           // Modification time (Unix epoch)
    dev: u64,             // Device ID (for inode identity)
    ino: u64,             // Inode number
}
```

Deleted entries are tombstoned in place (path_len=0, name_len=0, mtime=0)
rather than removed, keeping FileId indices stable.

### TrigramIndex

An inverted index mapping 3-character sequences to the files containing them.

```
Trigram encoding: (byte0 << 16) | (byte1 << 8) | byte2

Example: "hello.rs" → trigrams: ["hel", "ell", "llo", "lo.", "o.r", ".rs"]

TrigramIndex: HashMap<Trigram, Vec<FileId>>
┌─────────┬──────────────────┐
│ "hel"   │ [42, 87, 1203]   │
│ "ell"   │ [42, 87, 556]    │
│ "llo"   │ [42, 1203, 3001] │
│ ...     │ ...               │
└─────────┴──────────────────┘

Query "hello": trigrams ["hel","ell","llo"]
  → intersect posting lists
  → candidates: [42] (appears in all three)
  → verify substring match on candidate filenames
```

**Key optimization:** Intersection starts with the smallest posting list,
reducing the number of candidates checked against subsequent lists.

Uses `hashbrown::HashMap` for faster hashing than the standard library.

### IndexSnapshot

The serializable bundle that ties all three structures together:

```rust
struct IndexSnapshot {
    file_table: FileTable,
    string_arena: StringArena,
    trigram_index: TrigramIndex,
}
```

Serialized to disk via `bincode` as `index/index.bin`. Trigrams are indexed
from the **basename only** (not the full path) to keep index size manageable
and search focused on filenames.

---

## Query Engine

### Search Algorithm

```
Input: query string, result limit, optional boost scope, optional filter scope

                    ┌──────────────┐
                    │ query.len()  │
                    │   < 3 chars? │
                    └──────┬───────┘
                     yes   │    no
                ┌──────────┘    └──────────┐
                ▼                          ▼
        Linear Scan              Trigram Intersection
        (early termination       1. Extract query trigrams
         after 1000 misses)      2. Intersect posting lists
                │                3. Score each candidate
                │                          │
                └──────────┬───────────────┘
                           ▼
                    Score & Rank
                    1. Abbreviation match
                    2. Substring match
                    3. Context penalties
                    4. Sort & limit
```

### Scoring (0.0 to 1.0)

| Match Type | Score Range | Example |
|---|---|---|
| Exact basename match | 1.0 | query "main.rs" matches file "main.rs" |
| Prefix match | 0.9 - 0.99 | query "main" matches "main.rs" |
| Word boundary match | 0.7 | query "table" matches "file_table.rs" |
| Substring match | 0.5 | query "tab" matches "filetable.rs" |
| Trigram-only match | 0.3 | trigrams match but no clean substring |

### Abbreviation Matching

Four strategies evaluated in order (best score wins):

1. **Exact Prefix** (0.98-1.0) — Query matches start of filename or path component
2. **Component First Letters** (0.90-0.99) — First letters of path segments
3. **CamelCase / Word Boundary** (0.85-0.96) — Matches at uppercase letters or separators
4. **Sequential** (0.50-0.88) — Characters appear in order with gaps allowed

### Secondary Ranking

When primary scores are equal, tie-breaking uses (in order):

1. Context score — penalizes dependency caches, build outputs, tool directories
2. Modification time — prefer recently changed files
3. Path depth — prefer shallower paths
4. Path alphabetical

### Context Score Penalties

| Path Pattern | Penalty | Rationale |
|---|---|---|
| `/go/pkg/mod/` | -100 | Go module cache |
| `node_modules/` | -90 | npm packages |
| `.cargo/` | -90 | Rust crate cache |
| `library/caches/`, `.cache/` | -80 | OS/app caches |
| `library/developer/xcode/deriveddata/` | -80 | Xcode build cache |
| `target/`, `dist/`, `build/`, `out/` | -60 | Build outputs |
| `.git/` | -40 | Git internals |
| `.idea/`, `.vscode/` | -20 | IDE configuration |

### Scope Handling

vicaya keeps two distinct scope concepts:

- **Boost scope**: ranking context only; in-scope files receive up to `+120`
  points, decreasing with relative depth
- **Filter scope**: hard subtree restriction; out-of-scope files are excluded
  before ranking and before result limiting

This split lets the CLI and TUI preserve their current "search near me"
behavior while also supporting explicit subtree-restricted searches such as
`vicaya search "query.rs" --scope ~/code/github.com/example-repo`.

---

## Daemon Architecture

### Thread Model

The main thread accepts Unix socket connections and starts a worker for each
client. The watcher polls every 50 ms when idle and refreshes the live state.
A reconciliation thread starts an initial scan after loading an existing
snapshot and schedules a daily scan. Manual rebuilds use the same scan and
publication path.

Search workers take a read lock on `DaemonState`. The watcher takes short
write locks to apply prepared changes. The rebuild lock serializes full
rebuilds. The rebuild event lock orders live refreshes and the catch-up swap.
When both locks are needed, acquire the rebuild lock first, then the rebuild
event lock and finally the state lock.

### DaemonState

```rust
struct DaemonState {
    config: Config,
    index_file: PathBuf,                          // index/index.bin
    snapshot: IndexSnapshot,                      // In-memory index
    paths: BTreeMap<String, FileId>,               // Ordered path index
    hard_links: HashMap<(u64, u64), HashSet<FileId>>, // Shared metadata
    smriti_file: PathBuf,                         // smriti.json
    smriti: SmritiStore,                          // Local usage memory
    last_updated: i64,                            // Last update epoch seconds
    reconciling: bool,                            // True during rebuild
    initializing: bool,                           // First index is still being built
}
```

The ordered path index finds exact paths and enumerates subtrees by prefix.
The hard-link map shares size and modification time while each path retains
its own search entry.

The scanner records device and inode keys after any link count above one.
Before publication, one pass fills those groups with every matching path ID.
The map lives in memory. Live refreshes treat any linked observation in a
batch as evidence for the whole group. One read-side pass locates already
indexed peers for newly discovered keys before taking a write lock. The path
writer registers linked IDs on insert and removes IDs on delete or identity
changes. Rename and folder refresh use the same operations. After removals,
groups with fewer than two indexed paths can be discarded and rediscovered
on demand. A single stat showing one link leaves the group intact. Inode
reuse can affect cached metadata until the next refresh. Only filesystem
path refreshes can add or remove search entries.

Smriti is local usage memory. The daemon records accepted user actions
(`open`, `copy`, `reveal`, `print`, `enter`) through IPC, persists compact
path/action counters to `smriti.json`, and applies a bounded frecency boost to
normal matching search results. Smriti never creates non-matching search
results in Patra/Sthana; it only reorders candidates that already matched the
filename/path query. The Smriti TUI view lists usage-memory entries directly.

### Smriti Persistence

`smriti.json` lives beside the daemon state, normally:

```text
~/Library/Application Support/vicaya/smriti.json
```

The file is versioned JSON and written atomically via a temporary file, data
sync, rename, and parent-directory sync. Corrupt Smriti state is quarantined as
`smriti.json.corrupt.<timestamp>` before the daemon falls back to an empty
store; unreadable state still degrades with a daemon warning so search and file
actions continue to work. The feature can be disabled through
`[smriti] enabled = false` or `VICAYA_NO_SMRITI=1`.

### Snapshot Persistence

`index/index.bin` is a cache containing the file table, string arena and
trigram postings. Its header records the format version and payload CRC32.
The writer flushes and syncs a temporary file in the index directory, renames
it over the cache and syncs the parent directory. A process that dies before
the rename leaves the previous snapshot usable. The next index owner removes
abandoned temporary caches. The daemon also removes the obsolete journal
from older releases.

### IPC Protocol

Communication uses newline-delimited JSON over a Unix domain socket
(`daemon.sock`).

**Requests** (client → daemon):

| Variant | Fields | Purpose |
|---|---|---|
| `Search` | query, limit, scope, filter_scope, recent_if_empty | Execute search or return recent files |
| `Status` | — | Get daemon statistics |
| `Rebuild` | dry_run | Trigger full index rebuild |
| `Shutdown` | — | Graceful daemon shutdown |

**Responses** (daemon → client):

| Variant | Fields | Purpose |
|---|---|---|
| `SearchResults` | results (vec) | Search matches with path, name, score, size, mtime |
| `Status` | pid, build, indexed_files, trigram_count, arena_size, initializing, startup_notice, etc. | Daemon health and index stats |
| `RebuildComplete` | files_indexed | Confirmation after rebuild |
| `Ok` | — | Generic success (shutdown) |
| `Error` | message | Error description |

Requests are limited to 16 MiB per frame. CLI search responses may exceed
that size. Search buffers grow with the candidates and matches found.

### Single-Instance Enforcement

The daemon and offline rebuilds hold exclusive locks on `daemon.lock` in
the state directory and `.vicaya-index.lock` in the configured snapshot
directory. The snapshot lock also protects cleanup and writes when different
state directories use the same cache. The OS releases both locks when the
owner exits. If the socket is absent while the state lock is held, a client
reports that the index is busy. Once the socket is available, clients verify
the daemon with `Status` and use the reported PID for display.

Stop sends `Shutdown` on the same connection used for `Status`, then waits
for the socket to disappear and the owner to release its lock. The daemon cancels a scan in progress and
allows a snapshot write already underway to finish.

### Full Rebuild Process

1. Serialize rebuilds and start an in-memory queue before scanning.
2. Build a fresh snapshot and publish its persistent cache while clients
   continue reading the live state.
3. Replay queued paths while the watcher keeps applying live updates.
   During the first rebuild, copy queued scopes from the live index instead
   of walking them on disk. After a bounded number of passes, copy any
   remaining dirty scopes from the live index under the event barrier.
4. Swap the replacement under the state write lock. A watcher walk that
   overlaps the swap repeats its refresh against the new state. Retire the
   old state off the query path.

A failed scan leaves one retry pending. If the queue overflows on a warm
rebuild, keep serving the live index and retry. Startup retains scopes up to
an estimated 64 MB budget. If the startup queue reaches that ceiling, publish
with the buffered changes, report that the index is catching up, and bypass
the cooldown for one immediate reconciliation.

---

## Filesystem Event Handling

### Path Refresh

The watcher uses `notify` (FSEvents on macOS). File events refresh their
paths against the current filesystem. Folder moves, rename endpoints and
permission changes refresh their subtrees. Each path has its own entry, so
hard links coexist.
Walks do not follow symlinks. A case-only rename is resolved against the
names returned by the directory walk.

Changes to an ignore file within an indexed root refresh the directory
governed by those rules. Rules inherited from above a root take effect on
the next full reconciliation.
Missing roots are cleared from the index. The watcher checks each root's
resolved path and identity and reattaches when either changes. Dropped events or a
full notification queue request a background reconciliation. The watcher
drops excluded paths before queueing and coalesces duplicate notifications
into one refresh per path. It continues applying available path changes
while the reconciler scans. Overflow leaves one pending reconciliation,
including during a scan and its cooldown. The cooldown begins when the scan
finishes and is four times its duration, bounded between two seconds and
five minutes.

---

## TUI Architecture

### Event Loop

```
┌──────────────────────────────────────────────────────┐
│                  TUI Main Loop                        │
│                                                      │
│  ┌───────────────────────────────────────────────┐   │
│  │ 1. Collect worker events (non-blocking)       │   │
│  │ 2. Draw UI (ratatui)                          │   │
│  │ 3. Auto-clear stale messages (2s TTL)         │   │
│  │ 4. Check view/scope changes → trigger search  │   │
│  │ 5. Check query changes → 150ms debounce       │   │
│  │ 6. Schedule preview for selected result       │   │
│  │ 7. Poll keyboard events (50ms timeout)        │   │
│  │ 8. Handle input                               │   │
│  │ 9. Check quit                                 │   │
│  └───────────────────────────────────────────────┘   │
│           │                     ▲                    │
│           │ WorkerCommand       │ WorkerEvent        │
│           ▼                     │                    │
│  ┌──────────────────────────────┴──────────────┐     │
│  │           Worker Thread                      │     │
│  │  - 100ms receive timeout                    │     │
│  │  - Coalesces burst requests                 │     │
│  │  - IPC to daemon for search                 │     │
│  │  - Syntax-highlighted file preview          │     │
│  │  - Status polling every 2s                  │     │
│  └─────────────────────────────────────────────┘     │
│           │                                          │
│           │ Unix Socket IPC                          │
│           ▼                                          │
│  ┌─────────────────┐                                 │
│  │  vicaya-daemon   │                                 │
│  └─────────────────┘                                 │
└──────────────────────────────────────────────────────┘
```

### Terminal Input and Cleanup

Bracketed paste becomes one edit in the main query. The event loop replaces
line breaks with spaces and focuses the main input, including when a dialog
was open. A terminal guard restores raw mode, bracketed paste, mouse capture,
the alternate screen, and the cursor. The panic hook restores before printing
diagnostics. Signal handlers record termination for the event loop, which
restores the terminal before re-raising the signal.

### Two-Layer Debouncing

The TUI uses two complementary debouncing mechanisms to prevent query flooding
during search-as-you-type:

```
User types: "h"  →  50ms  →  "e"  →  50ms  →  "l"  →  50ms  →  "l"  →  50ms  →  "o"
                                                                          │
Layer 1 (TUI, 150ms): ─────────────────────────────────── only "hello" sent ──►
                                                                          │
Layer 2 (Worker, coalesce): ─────────────── if burst arrives, keep latest ──►
                                                                          │
Daemon receives: one search for "hello"                                   │
```

**Layer 1 — TUI Query Debounce (150ms):** The main event loop tracks
`last_search_sent_at`. A new search is triggered only if 150ms have elapsed
since the last search was sent. Empty queries bypass the debounce for immediate
recent-file display.

**Layer 2 — Worker Request Coalescing (100ms timeout):** The worker thread
receives commands with a 100ms timeout, then drains any remaining commands
non-blocking. Only the most recent search/preview request is kept; earlier
ones in the burst are discarded.

### Worker Thread

The worker thread handles all I/O off the main thread:

**Commands** (main -> worker):
- `Search { id, query, limit, view, boost_scope, filter_scope, niyamas }` — Execute filename search via daemon IPC, Smriti search via daemon IPC, or scoped content search locally for `Antarvicaya`
- `Preview { id, path, anchor_line }` — Load and syntax-highlight file preview, optionally centered near a content match
- `Quit` — Shut down worker

**Events** (worker -> main):
- `SearchResults { id, results, error }` — Search completed
- `PreviewReady { id, path, title, lines, truncated, anchor_line }` — Preview loaded
- `Status { status }` — Periodic daemon status update

Both search and preview use incrementing IDs so the main loop can discard
stale results when the user has already moved on.

### Client-Side Filtering (Niyamas)

The TUI parses structured filters from the query string and applies them
after receiving results from the daemon:

| Filter | Syntax | Example |
|---|---|---|
| Type | `type:file` or `type:dir` | `main type:file` |
| Extension | `ext:rs,go,py` | `config ext:toml` |
| Path | `path:src/` | `main path:crates/` |
| Size | `size:>1mb,<100mb` | `dump size:>10mb` |
| Modified | `mtime:>7d` or `mtime:<2024-01-15` | `readme mtime:>30d` |

### Preview

File previews are built in the worker thread with syntax highlighting via
the `syntect` crate. Limits: 256KB max file size, 4000 max lines. Directory
previews list up to 200 entries.

### Key Timings

| Constant | Value | Location |
|---|---|---|
| Event poll interval | 50ms | `app.rs` main loop |
| Search debounce | 150ms | `app.rs` query change check |
| Worker receive timeout | 100ms | `worker.rs` command receive |
| Status poll interval | 2s | `worker.rs` |
| Message auto-clear | 2s | `app.rs` error/success display |
| Daemon startup wait | 500ms | `main.rs` |

---

## Design Decisions

### Why trigrams over suffix arrays?

Suffix arrays provide exact substring matching but require O(n) space
proportional to the total text length. For millions of filenames, the suffix
array would be enormous. Trigrams trade precision for compactness: the inverted
index is much smaller, and false positives are eliminated by a verification
step. The "smallest posting list first" intersection strategy makes query time
proportional to the rarest trigram rather than the total file count.

### Why bincode for index serialization?

Bincode is a compact binary format with fast encode/decode and native Rust
serde support. It produces smaller files than JSON or MessagePack and avoids
the complexity of zero-copy formats like rkyv (which requires unsafe code and
careful lifetime management). The tradeoff is that bincode is not
human-readable, but the index is a cache that can always be rebuilt.

### Why RwLock over lock-free structures?

The read-heavy workload (many concurrent queries, infrequent writes) maps
naturally to a read-write lock. Lock-free structures (dashmap, crossbeam
skip lists) would add complexity without measurable benefit because:
- Writes are infrequent (filesystem events are batched)
- Write locks are held briefly (individual update application)
- Read locks are never contended with each other

### Why two layers of debouncing?

Neither layer alone is sufficient:
- **TUI debounce only:** Burst keystrokes within the 150ms window would each
  generate a request, wasting IPC round-trips
- **Worker coalescing only:** Every keystroke would cross the channel boundary,
  creating unnecessary allocations and channel pressure
- **Both together:** The TUI suppresses most redundant requests at source, and
  the worker catches any remaining bursts that slip through

---

## Performance Characteristics

### Query Latency

- **Target:** <20ms for trigram-indexed queries over millions of files
- **Short queries (<3 chars):** Linear scan with early termination after 1000
  consecutive misses
- **Long queries (>=3 chars):** Trigram intersection, typically sub-millisecond
  for the index lookup, with scoring overhead proportional to candidate count

### Memory Efficiency

- **StringArena:** Single contiguous allocation for all paths — no per-string
  heap overhead
- **FileTable:** Dense `Vec<FileMeta>` — no hash table overhead, O(1) lookup by
  FileId
- **TrigramIndex:** One `HashMap<Trigram, Vec<FileId>>` — trigram space is
  bounded (at most 256^3 ≈ 16.7M unique trigrams, far fewer in practice)
- **Tombstoning:** Deleted files are zeroed in place rather than removed,
  avoiding vector compaction costs

### Indexing

- Scanner uses the `ignore` crate for traversal, honoring `.gitignore`,
  `.ignore`, and `.git/info/exclude` by default while preserving configurable
  exclusion patterns
- Trigrams are extracted only from basenames, keeping the index compact
- `respect_ignore_files = false` disables repository ignore-file handling; this
  changes index membership and requires a rebuild

### Content Search

- Content search is deliberately not indexed. `vicaya grep` and the TUI
  `Antarvicaya` drishti run scoped, local process searches through
  `vicaya-core::content_search`.
- Engine policy is fast first: `rg` when available, then `git grep` inside a git
  worktree, then plain recursive `grep` only when requested or when
  `[content_search] allow_slow_fallback = true`.
- TUI rows encode `file:line:column` plus a compact snippet. The preview pane
  jumps near the selected match and reuses the existing syntax-highlighted file
  preview path.

### IPC

- Unix domain socket — no network overhead, kernel-buffered
- Newline-delimited JSON — simple, debuggable, adequate throughput for
  interactive use
- Blocking writes prevent truncation on large result sets

---

## Keeping This Doc Updated

This document should be updated when:

- Core data structures change (FileTable, StringArena, TrigramIndex, DaemonState)
- IPC protocol or message types are added or modified
- Daemon thread model changes (new threads, different synchronization)
- Persistence format changes (index.bin format)
- New crates are added to the workspace
- Query scoring algorithm changes
- TUI debouncing or event loop timing changes

**Review checklist before committing architecture changes:**

1. Do the ASCII diagrams still reflect the actual component relationships?
2. Are all crate dependencies accurate?
3. Do the listed constants match the source code?
4. Are the design decision rationales still valid?
