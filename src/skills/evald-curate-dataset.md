---
name: evald-curate-dataset
description: Turn traces stored in evald into an eval dataset. Use when the user wants to collect failing or interesting LLM calls, traces or agent sessions from evald into a dataset to evaluate against, or to add items to an existing dataset.
---

# Curate an evald dataset

evald stores this machine's LLM and agent traces. An eval dataset is JSONL, one item per line:
`output` (what the model said), and optionally `id`, `input`, `expected_output`, `span_id`,
`trace_id`, `session_id`, `context` and `metadata`. An item that names a `session_id` or
`trace_id` and has no `output` is scored on what that session or trace did. Each dataset has a
manifest (`<name>.manifest.json`) with its items' hashes and the queries they came from.

## 1. Find the items

Query the store with the `sql` tool of evald's MCP server (or `evald query`). The tables are
`spans` and `scores`; `scores.target_id` joins `spans.span_id`. Leave evald's own spans out
with `COALESCE(service_name, '') NOT LIKE 'evald.%'`.

```sql
-- calls that failed (OTLP status 2 is an error)
SELECT span_id, trace_id, input_value, output_value, model FROM spans
WHERE status_code = 2 AND COALESCE(service_name, '') NOT LIKE 'evald.%'
ORDER BY start_unix_nano DESC LIMIT 50

-- answers a judge scored low
SELECT s.span_id, s.trace_id, s.input_value, s.output_value FROM spans s
JOIN scores c ON c.target_id = s.span_id
WHERE c.name = 'judge_qa_correctness' AND c.num_value < 0.5
```

Columns fill fields by name: `id`; `input` or `input_value`; `output` or `output_value`;
`expected` or `expected_output`; `context`; `trace_id`; `span_id`; `session_id`. Every other
column goes into the item's `metadata`. A query that returns `session_id` (or `trace_id`) and no
output column makes items that name whole sessions (or traces), for trajectory evaluators and
agent judges. Run the query on its own first and check the rows are the ones you mean.

## 2. Add them

- **Over MCP**: call `add_to_dataset` with `dataset` (a name: letters, digits, `.`, `_`, `-`)
  and `sql` (or `items`, a list of item objects). It writes
  `<data_dir>/datasets/<name>.jsonl`, adds to an existing dataset, leaves out items whose input
  and expected output it already holds, and records the query in the manifest. It needs the
  server's `datasets` write scope (`evald serve --mcp-allow-writes=datasets`). If the tool is
  not listed, the scope was not granted: ask the user rather than working around it.
- **From the CLI** (on a store no `evald serve` holds):
  `evald dataset from-sql "<query>" --out <path>.jsonl --dedupe`, with `--append` to add to an
  existing file.

## 3. Make it gradeable

Items from traces carry what the model said, not what it should have said. Exact-match style
evaluators need an `expected_output` on each item: write it in, then run
`evald dataset manifest <path>.jsonl` so the manifest matches again. A judge rail such as
`answer_relevancy` or `g_eval` grades without one. Give every item an `id`: runs are compared
item by item through it.

Tell the user how many items were added, how many were left out as duplicates or for having no
output, and the dataset's path.
