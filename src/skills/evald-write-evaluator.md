---
name: evald-write-evaluator
description: Write or extend an evald eval config (eval.yaml) with evaluators, judges and thresholds, and run it. Use when the user wants to measure an LLM app or agent with evald, add a check to an eval, or gate CI on a score.
---

# Write an evald evaluator

An eval is a YAML file: a dataset, the evaluators that score each item, optional LLM judges,
and thresholds that gate the run.

```yaml
# yaml-language-server: $schema=https://raw.githubusercontent.com/lucheeseng827/evald/main/docs/schemas/eval-config.schema.json
name: refunds
dataset: ./dataset.jsonl          # relative to this file
evaluators:
  - type: non_empty
  - type: exact_match
    normalize: true
  - type: contains_all
    substrings: ["refund", "5 business days"]
judges:
  - rail: qa_correctness
    provider: anthropic           # or `endpoint:` naming an entry of `endpoints:`
    model: claude-sonnet-5-5
thresholds:
  non_empty: 1.0                  # an evaluator's (or judge's) mean must reach this
  judge_qa_correctness: 0.8
budget:
  max_cost_usd: 2.00              # what the judge calls may cost; also max_calls
```

`evald eval init --dir evals/<name> --from-sql "<query>"` writes a starting `eval.yaml` and its
dataset from stored traces.

## Evaluators (deterministic, no network)

`exact_match`, `contains` (`substring`), `contains_all` / `contains_any` (`substrings`),
`regex` (`pattern`), `json_valid`, `json_schema` (`schema`), `non_empty`, `length_bounds`
(`min`, `max`), `levenshtein` (`threshold`), `numeric_tolerance` (`tolerance`),
`equals_numeric`, `latency` (`max_ms`), `cost` (`max_usd`), `language_match`, `script`. For
items that name an agent session or trace there are trajectory evaluators too, such as
`tool_choice` (`tools`, `order`) and `tool_args` (`schemas`). An evaluator that lacks what it
needs (an item with no `expected_output`, say) skips the item rather than failing it. Prefer
these: they cost nothing and give the same answer every time.

## Judges (an LLM grades each item)

`rail` is one of `g_eval` (needs `criteria`), `qa_correctness`, `answer_relevancy`,
`faithfulness`, `hallucination`, `context_precision`, `context_recall`, `toxicity`, `bias`,
`goal_completion`, `tool_selection`, `rubric`, `categorical`. A judge's score name is
`judge_<rail>` unless it sets `name`. To score several criteria, prefer one `rubric` judge (a
`rubric:` list of `name` and `criteria`) to one judge per criterion: it makes one call per item,
and each criterion is still its own score, `<judge name>.<criterion>`, with its own threshold.
To find out what is failing, give a `categorical` judge (a `categories:` list of `name` and
`description`) a dataset of failing items or sessions: each gets one label, stored as the
score's `str_value`, and `GROUP BY str_value` counts them. It never gates and takes no
threshold. A judge's scores mean
something only once it is calibrated against human labels (see the evald-calibrate-judge
skill).

## Run it

- **Over MCP**: `run_eval` with `config` set to the path of the eval.yaml. It needs the
  server's `evals` scope, and reads the config and its dataset only from under the server's
  eval root (its data directory unless the server was started with `--mcp-eval-root`). Without
  the `judge-calls` scope its judges make no call: each item is answered from the judge cache,
  and an item the cache does not hold fails the run. Do not try to get around a refusal; tell
  the user which scope or root is missing.
- **From the CLI**: `evald eval run --config eval.yaml` (judges need a build with
  `--features judge` and the provider's key in its environment). It exits 1 when a threshold is
  missed, which is what gates CI. `evald eval run --estimate` says what the judges would cost
  first, without calling them.
- **A run its budget stops** exits 2 without storing its scores, and prints its run id and the
  `--resume <run_id>` command that continues it. A resume needs a higher budget
  (`--max-calls`, `--max-cost-usd`): ask the user before raising what they agreed to spend.

Report the run id, each evaluator's mean and whether it passed. Compare it with an earlier run
before calling a change better or worse (the evald-read-compare skill).
