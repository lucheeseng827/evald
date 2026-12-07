---
name: evald-calibrate-judge
description: Check whether an evald LLM judge agrees with human labels before its scores are trusted. Use when the user adds a judge to an eval, asks whether a judge can be trusted, or a judge-scored result is about to drive a decision.
---

# Calibrate an evald judge

A judge's scores are evidence only once it is known how often it agrees with a person on these
items. You cannot supply the human side: the labels must come from the user or their team.

## 1. Labels

50 to 100 items is enough to start. People label them in a queue:

- `evald review --rubric correct=pass --reviewer <name> --sql "SELECT span_id FROM spans WHERE …"`
  in a terminal (`p`/`f` per item), or the Review view of evald's console. A range rubric is
  `name=1..5`.
- A second reviewer on the same queue shows how well two people agree, which is about the most a
  judge can be expected to match.
- Over MCP, `add_score` (with the `scores` scope) writes one score onto a span, trace or session.
  Use it only for labels a person gave you, never for your own judgment.

## 2. The judge's scores

Run the eval with the judge on the same items: `run_eval` over MCP, or
`evald eval run --config <eval.yaml>`.

## 3. Compare

`evald eval calibrate --judge judge_<rail> --human <label name>` pairs the judge's score with the
reviewers' mean on each item. Read, in order:

- **Cohen's kappa** for pass/fail: agreement beyond what the two sides' own pass rates give by
  chance. A judge that passes everything can agree 90% with a mostly-passing label set and
  still have a kappa of 0. As a reading aid, 0.61 to 0.80 is "substantial", above 0.80 "almost
  perfect", and under 0.4 makes the judge advisory at best.
- **bias**: whether the judge scores higher or lower than people on average, with its interval.
- **MAE**: the typical size of its error.
- The reviewers' own agreement, when there are two or more.

## 4. Stability

Run the same eval twice more with `--no-cache`, then
`evald eval calibrate --judge judge_<rail> --runs "<run1>,<run2>,<run3>"`. A verdict that moves
between identical runs is noise.

A calibration holds for the judge's weights: a different model, quantisation or `ollama pull`
over the same tag is a new judge to calibrate. Report the kappa, the bias and the stability, and
let the user decide whether the judge is good enough.
