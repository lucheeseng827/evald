---
name: evald-read-compare
description: Compare two evald eval runs and say whether a change made things better, worse or nothing measurable. Use when the user asks if a prompt, model or code change regressed an eval, or wants an eval comparison explained.
---

# Read an evald comparison

Get it with the `compare_runs` tool of evald's MCP server (`run_a` is the baseline, `run_b` the
candidate) or `evald eval compare <run_a> <run_b> --json`. Each row is one evaluator.

## What each field says

- `a`, `b`: the evaluator's mean in each run. `delta` is `b - a`; negative means run B scored
  lower.
- `p_value`, `ci_low`, `ci_high`: a t-test on the difference. The interval is the range the
  true delta plausibly lies in at the chosen `alpha` (0.05 by default).
- `test`: `paired` when both runs scored exactly the same items (by item `id`). This is the
  sensitive one: each item is compared with itself. `welch` otherwise, and `unpaired_because`
  says why (items without an `id`, a different item set). Prefer fixing that to reading a
  Welch result: give every dataset item an `id` and rerun.
- `bootstrap_ci`: with a paired test, a second interval that does not assume normal scores. Trust
  a result where both intervals agree.
- `judge_changes`: the judge's model or weights differ between the runs. A judge-scored delta
  then mixes the change under test with the change of judge, so do not attribute it to the
  change.
- `dataset_change`: the runs were scored on different test cases. Their means are not
  comparable as a before and after.
- `non_inferiority` (with a `margin`): whether run B is shown no worse than run A by more than
  the margin, per evaluator and per slice. "Inconclusive" is not "no worse".

## How to say it

- **A regression**: `delta` is negative and the whole interval is below 0 (`p_value` under
  `alpha`). Name the evaluator and the size of the drop.
- **An improvement**: positive `delta`, interval above 0.
- **No measurable change**: the interval spans 0. Do not call it better or worse, whatever the
  sign of `delta`. With a handful of items an interval is wide, so say how many items there
  were.

Then show the items behind a drop: `failing_items` with run B's `run_id` (and the `evaluator`)
lists its lowest-scoring items, each with the span or trace it scored, and `get_trace` shows
what happened on one.
