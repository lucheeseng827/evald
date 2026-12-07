# evald on-disk format

evald's state is a directory of **plain files** — a write-ahead log, Snappy Parquet
blocks, and two redb tables. Nothing here is a private encoding you need evald to
read: the spans and the metrics rollups are Parquet, and DuckDB, pandas or any Arrow
reader opens them directly. This page is the contract for that directory: what the files are, what
evald guarantees about them across releases, and what happens when the two do not
match.

**Current format version: 2.** Format 2 is format 1 plus `metrics/` ([below](#format-2-the-metrics-store)).

## The marker

Every data-dir carries a `FORMAT` file at its root:

```json
{
  "format": 2,
  "evald_version": "0.6.0",
  "created_unix_ms": 1795536000000
}
```

It is written when the directory is first used, and read on every open. A
directory that got its marker some other way says so in `stamped_from`:
`"legacy"` for one written before the marker existed, `"format 1"` for one
`evald migrate` took from format 1 to 2.

The marker is the only thing that has to be understood before anything else is
read, which is why it is one small JSON file rather than a header inside a
database.

## The compatibility policy

1. **A release reads its own format and the one before it.** Upgrading evald never
   requires exporting and re-importing. `evald migrate` reports what a data-dir
   needs and does it.
2. **A newer data-dir is refused, with an explanation.** If the directory says
   format 3 and the binary understands 2, evald exits rather than opening it
   optimistically:

   ```
   data-dir evald-data is on-disk format 3, written by evald 9.9.9;
   this evald (0.6.0) reads formats up to 2.
   Upgrade evald — a data-dir is never downgraded (docs/FORMAT.md).
   ```

   Opening it anyway is the failure mode this rule exists to prevent: an older
   binary that silently ignores what it does not recognise writes a directory only
   it can read.
3. **A directory with no marker predates the freeze.** It is stamped in place, as
   format 1. No block is rewritten, nothing moves — the layout was already format 1;
   only the statement of it was missing. It is not stamped as the current format: an
   older evald must still open a directory it wrote.
4. **A format change is a version bump and a migration**, never a silent
   reinterpretation of existing bytes. `tests/format_freeze.rs` reads a committed
   directory of every format this release reads (`tests/fixtures/format-v1/` and
   `format-v2/`) on every CI run, so a change that breaks one fails the build rather
   than a user's upgrade.
5. **Opening never migrates.** Only `evald migrate` changes a directory's format, so
   the step that locks out an older binary is one an operator takes, after a backup.

## The layout

```text
evald-data/
├── FORMAT                    # the marker above
├── wal/                      # write-ahead log — the ACK boundary
│   └── 00000000000000000042.wal
├── blocks/                   # cold tier — Snappy Parquet, time-partitioned by span start (UTC)
│   ├── 2026/07/07/17/00000000000000000041-0.parquet     # a flush block
│   ├── 2026/07/07/17/merged-…-….parquet                 # an hour merge
│   └── 2026/07/07/day-…-….parquet                       # a day merge
├── blobs/                    # oversized payloads offloaded out of the spans
├── metrics/                  # format 2: the LLM-serving metrics store
│   ├── state.json            # the checkpoint: each counter's last value, the last closed minute
│   ├── 2026/11/24/16/m-29925600.parquet   # one block per closed minute (UTC hour, unix minute)
│   ├── 2026/11/24/15/h-498759.parquet     # a past hour's minutes, merged (unix hour)
│   └── 2026/11/23/d-20415.parquet         # a past day's blocks, merged (unix day)
├── index.redb                # trace_id → block, and the compaction watermark
└── scores.redb               # the Score store
```

`index.redb` is the source of truth for which blocks are committed. A Parquet file
it does not name is not part of the store — it is either a crashed flush's orphan
or a merge input past its grace, and it is swept.

### WAL segments

`<seqno:020>.wal`, frames of `[u32 length][u32 crc32][JSON span batch]`. A segment
is sealed at the configured span threshold and deleted once its spans are durable
in a block. A torn final frame (a crash mid-append) stops replay at the last intact
record.

### Block files

Every block is Parquet with the same schema, whatever wrote it. The file name
records where its rows came from:

| Name | Written by | Covers |
|---|---|---|
| `<seqno:020>-<idx>.parquet` | a WAL flush | one sealed segment, one partition |
| `merged-<lo:020>-<hi:020>.parquet` | an hour merge | seqnos `lo..=hi` in that hour |
| `day-<lo:020>-<hi:020>.parquet` | a day merge | seqnos `lo..=hi` in that day |

Each block also carries key-value metadata in its Parquet footer, so a consumer
that only has the file knows what it is:

| Key | Meaning |
|---|---|
| `evald.format` | the on-disk format version the block was written at |
| `evald.block_kind` | `flush` or `merged` |
| `evald.seqno_lo` / `evald.seqno_hi` | the WAL seqno range the rows came from |
| `evald.merged_from` | JSON array of the block paths this one replaced (merged blocks only). Since 0.6.0 a merge of merged blocks lists every block it replaces, its inputs and theirs; one written before lists only its direct inputs |
| `evald.writer` | the evald version that wrote it |
| `evald.price_tables` | JSON array of the price-table versions whose derived costs the rows may hold: the table in force when a flush wrote it, the union of the inputs' for a merge. Since 0.3.0; absent before, and informational — nothing per span records its table, and `evald cost --price-table` re-prices from the stored counts |

`evald.merged_from` is what makes merging safe for anything mirroring the
directory: the fleet uploader reads it to retire the blocks a merge replaced,
instead of shipping both and double-counting the spans. A reader that cannot open
the store's index, because a running evald holds it, takes a merged block as
committed once every block it replaced has left the directory and no other merged
block there names one of them. `evald export` and the fleet uploader both do.

### Metrics blocks

`metrics/YYYY/MM/DD/HH/m-<unix minute>.parquet`: one Snappy Parquet file per closed
minute, in the UTC hour the minute falls in, written by the metrics store
([API.md § POST /v1/metrics](./API.md#post-v1metrics)). A minute with no rows (only
counters' first points, which set a baseline and add nothing) writes no block. Should a
block for a minute already exist, the new one is written beside it as
`m-<minute>-<n>.parquet` and never over it.

One row per stream per minute, sorted by service, name, labels, source and scope. A stream
is a source, an instrumentation scope, a metric name and a label set:

| Column | Type | Meaning |
|---|---|---|
| `minute_unix` | int64 | The minute's start, in Unix **seconds** (a multiple of 60) |
| `name` | string | The metric name, as sent (`vllm:num_requests_running`) |
| `unit` | string | Its unit, as sent (often empty from a Prometheus scrape) |
| `kind` | string | `gauge`, `sum`, `histogram` or `summary` |
| `labels` | string | The point's attributes, a JSON object with sorted keys and string values |
| `resource` | string | The source's resource attributes, a JSON object with sorted keys |
| `scope` | string | The instrumentation scope's name (empty when the sender gives none): two libraries reporting one metric are two streams. Its version is not part of the stream, so upgrading a Collector does not start new ones |
| `service` | string? | `service.name` from the resource |
| `host` | string? | `host.name`, else `server.address`, else `service.instance.id` |
| `model` | string? | The first of the labels `model_name`, `gen_ai.request.model`, `gen_ai.response.model`, `model` |
| `gpu` | string? | The `gpu` label (DCGM's GPU index) |
| `gauge_last`, `gauge_min`, `gauge_max` | float64? | A gauge's newest value in the minute, and its extremes |
| `sum_delta` | float64? | A counter's increase over the minute (a cumulative counter's restart counts from zero, unless its start time is its own time: OTLP's reset with an unknown start is a baseline). A delta point sent twice (same stream, start and end time) counts once |
| `hist_count`, `hist_sum` | uint64?, float64? | A histogram's or summary's increase in count and sum |
| `hist_bounds` | string? | A histogram's explicit bounds, as a JSON array; `[]` when it sent no buckets, or changed its bounds within the minute (its count and sum still add up) |
| `hist_buckets` | list<uint64>? | A histogram's per-bucket increases, one more than the bounds (empty with `[]` bounds) |

The footer carries `evald.format` and `evald.metrics.minute` (the unix minute).

**Merged metrics blocks.** A closed minute is its own block, so a day would be 1,440 files, four
times the bytes of the same day in one. The store merges them once a period can gain no more:

| Name | Where | Covers |
|---|---|---|
| `m-<unix minute>[-<n>].parquet` | `metrics/YYYY/MM/DD/HH/` | one closed minute |
| `h-<unix hour>[-<n>].parquet` | `metrics/YYYY/MM/DD/HH/` | the blocks of a past UTC hour, merged |
| `d-<unix day>[-<n>].parquet` | `metrics/YYYY/MM/DD/` | everything in a past UTC day, merged |

- **When.** A point is refused once its minute's close time has passed, unless that minute is
  still open. So a period ends for good once its last minute has closed and its close time has
  passed: an hour at `HH+1:00:15`, a day at `00:00:15` the next day. The store checks every
  minute. A past hour with two blocks or more merges into an hour block. A past day with two or
  more merges everything in it, hour blocks and minutes alike, into a day block, so a store holds
  about one block per past day, one per past hour of today, and one per minute of this hour. A
  row is rewritten at most twice.
- **What a merged block holds.** Its inputs' rows, unchanged and none dropped. They are sorted
  series-major, as a minute's are, when the inputs hold at most 32 MiB of uncompressed column
  data; a larger merge is written in its inputs' order, a batch at a time, so a merge's memory
  stays bounded. The footer carries `evald.format`, `evald.metrics.hour` or `evald.metrics.day`
  (the unix hour or day), and `evald.merged_from`: a JSON array of the data-dir-relative paths it
  replaced (`metrics/2026/11/24/15/m-29925540.parquet`, …): its inputs and everything they
  replaced, as a span merge's list does. So a day block names the minutes of its hours, though
  they were removed long before it was written, and an export that shipped those minutes retires
  them when the day block lands. A merged block's name is one no block on disk has and no list
  names.
- **Which blocks are read.** Every block under `metrics/`, except one that a merged block on
  disk names in its `evald.merged_from`. A merged block can only name blocks in its own hour or
  day, so evald opens its list only while another block on disk lies in that period. A merge writes its block whole (temporary file, fsync,
  rename, directory fsync) before it removes anything, so a reader sees each row once, from the
  inputs before the rename and from the merged block after it. The inputs stay for at least
  `--cold-merge-grace-secs` (default 60) after the merge, since a query that listed them moments
  before may still be reading them. The first pass after that removes them, and a past
  period's directory left empty with them. A crash anywhere in this leaves inputs that their merged block still
  names, and they are removed after the restart.
- **Retention** (`--metrics-retention`, default 30 days, `off` keeps everything) removes every
  block whose last minute is older than the window, a merged block's inputs included. A block is
  removed whole, so a day block goes once its whole day is past the window. Removals go minutes,
  then hours, then days, each made durable before the next, and one that fails ends the pass: a
  block never goes before the blocks it replaced. It is removed with no
  grace, as span retention removes a block: a query that is reading a block at that moment fails,
  and run again it reads without it.
- **A file the store did not name** this way is read like any block, but never merged or
  removed.

`metrics/state.json` is the checkpoint: the newest closed minute, and each cumulative
counter as it stood at the end of the newest closed minute it appeared in (its last point's
time, start time and value, with a histogram's buckets). A restart takes each counter up from
there instead of re-baselining it, and since the checkpoint never runs ahead of the closed
minutes, a cumulative counter's first point after a crash carries the increase of the minutes that were
still open. It is JSON,
versioned by its own `version` field, and internal: read the blocks, not it. One that does not
parse stops evald from opening the store rather than guessing; restore it from a backup, or
remove it, and each counter starts again from its next point.

A minute is closed by writing the checkpoint first and then the block, each to a temporary
file that is fsynced and renamed into place, with the directory fsynced after. A crash
between the two loses that minute's block and never counts an increase twice, since the
checkpoint already holds the counters past it. A minute whose write fails is lost the same
way; the others are still written, and a clean stop that loses one exits non-zero. A `*.tmp` under `metrics/` is a crashed
write, removed when the store opens. Blocks are not indexed: every `.parquet` under
`metrics/` is part of the store, unless a merged block names it as replaced (above).

## Merged blocks

Every sealed WAL segment becomes a block, so without merging the block count only
grows — and so does the set of files a query has to open, until scans fail with
`Too many open files`. Cold-to-cold compaction bounds it:

- An hour partition's blocks merge once enough blocks **of a similar size** have
  accumulated (`--cold-merge-threshold`, default 16). Merging only within a size
  class is what keeps write amplification logarithmic: sixteen small blocks become
  one block several sizes up, which is not an input again until sixteen of *its*
  size exist. Merging everything on every pass would re-read the whole partition
  each time.
- A fully-past UTC day collapses into day blocks once nothing has been written
  into it for `--cold-merge-day-quiet-secs` (default an hour), so a low-volume
  store's block count grows per day rather than per hour, and a backfill does not
  have the day rewritten on every tick.
- No merged block exceeds `--cold-merge-max-spans` rows (default 1,000,000), so
  retention — which drops blocks whole — stays granular.
- A merge keeps one row per `(trace_id, span_id)` across its inputs, the first in
  seqno order. Copies of a span flushed from two WAL segments (a client's resend,
  an exporter's retry that landed in the next segment) become one, so a merged
  block can hold fewer rows than its inputs together. A flush likewise writes one
  copy of each span its segment holds.

A merge is committed the way a flush is: the output is written to a temp file,
fsynced, renamed into place, and the directory fsynced; then **one** redb
transaction swaps the inputs for the output. Only after that commit is an input
unreferenced, and it is not deleted immediately — a query that listed it moments
earlier is still reading it, so it stays for `--cold-merge-grace-secs` (default
60) and is then reclaimed. A crash at any point leaves either the old blocks or
the new one indexed, never both, and the unreferenced file is swept.

`evald compact` runs the same merge on demand and collapses a partition fully,
ignoring the tick's size classes and quiet window.

## Reading the blocks without evald

The blocks are ordinary Parquet:

```sql
-- DuckDB, over a whole store
SELECT model, COUNT(*) FROM read_parquet('evald-data/blocks/**/*.parquet') GROUP BY model;
```

Two things to know. Rows are deduplicated by `(trace_id, span_id)` on evald's read
path; blocks written across a crash window can briefly overlap, and copies of a
span sent twice can sit in two blocks until those merge — so add
`SELECT DISTINCT ON (trace_id, span_id)` (or `GROUP BY`) if exactness matters more
than speed. And spans still in the WAL are not in `blocks/` yet; `evald query`
unions them, a raw Parquet scan does not.

The metrics blocks read the same way:

```sql
-- requests running on each vLLM server, minute by minute
SELECT to_timestamp(minute_unix) AS minute, host, gauge_last
FROM read_parquet('evald-data/metrics/**/*.parquet')
WHERE name = 'vllm:num_requests_running'
ORDER BY minute;
```

For a minute after a merge (`--cold-merge-grace-secs`), and after a crash in that minute until
evald restarts, a merged block and the blocks it replaced are both on disk, so a raw scan counts
their rows twice. Leave out the files any block names in its `evald.merged_from`, or read through
evald, which does. Rows are not otherwise duplicated: a stream has one row per minute.

Through evald, the same rows are the SQL `metrics` table, which joins `spans`
([API.md § Spans beside the server's state](./API.md#spans-beside-the-servers-state)).

## Format 2: the metrics store

Format 2 adds `metrics/` and changes nothing else: the WAL, the span blocks, their
schema and the redb tables are format 1's, byte for byte. `metrics/` holds minute, hour and day
blocks and the checkpoint ([§ Metrics blocks](#metrics-blocks)). `tests/fixtures/format-v2/`
holds two minute blocks, the hour block that merged them (beside them, as the merge's grace
leaves them) and the checkpoint.

- **This evald serves a format-1 directory as it is.** Spans, scores, queries and
  the console work; the metrics store is off, and `POST /v1/metrics` and the gRPC
  `MetricsService` answer `UNIMPLEMENTED` with a message that says to run
  `evald migrate`. `evald migrate --check` reports it as a warning, not a failure.
- **`evald migrate` takes format 1 to 2** by creating `metrics/` and re-stamping the
  marker (`"stamped_from": "format 1"`). It rewrites no file. A directory with no
  marker is stamped as format 1 first, in the same run.
- **It is one-way.** An evald that reads formats up to 1 (0.6 and older) refuses a
  format-2 directory, as rule 2 says it must. To go back, restore the backup taken
  before the migration.

## Changing the format

If you are making a change that alters what is on disk:

1. Decide whether it is compatible. Adding a Parquet key-value key or a new
   optional JSON field is not a format change — readers ignore what they do not
   know. Renaming a column, changing a partition layout, or changing what a file
   name means is.
2. For a real change: bump `FORMAT_VERSION` in `src/store/format.rs`, write the
   migration, and record the new format's fixture
   (`EVALD_REGEN_FIXTURE=1 cargo test --test format_freeze regenerate -- --ignored`,
   which writes `tests/fixtures/format-v<N>/` for the format the build writes) as a
   **separate, deliberate** commit, with tests that read it. The older fixtures stay
   as they are: each is the evidence that its format still opens, and this build
   could not write them anyway.
3. Keep reading the previous version. The policy above is a promise about
   upgrades, not an aspiration.
