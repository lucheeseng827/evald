# Monitors: alerts you can test

`evald serve --monitors rules.yaml` evaluates SQL rules over the store on a schedule and sends
an alert when one crosses its threshold. `evald monitor test rules.yaml --since 30d` replays the
same rules over stored history first, so a rule is known to fire before it is trusted to.

These monitors are for teams that run no Prometheus. If you have one, keep using
[`/metrics`](./OPERATIONS.md#metrics) and its alerting rules. Both can run at once.

## A rule

```yaml
webhooks:
  - name: oncall
    url: https://alerts.example.internal/hooks/evald
    secret_env: EVALD_MONITOR_SECRET   # the signing key, read from the environment at startup

monitors:
  - name: session-cost
    sql: |
      SELECT session_id AS session, SUM(cost_usd) AS value
      FROM spans
      WHERE start_unix_nano >= {start} AND start_unix_nano < {end}
        AND session_id IS NOT NULL
      GROUP BY session_id
    group_by: [session]
    above: 5.0
    window: 1h
    every: 5m
    summary: "session {session} spent ${value} in the last hour"
    webhook: oncall
```

The query is ordinary evald SQL over `spans` and `scores` ([API.md § POST /v1/sql](./API.md#post-v1sql)). It returns
one row per group: the `group_by` columns and a numeric `value`.

| Key | Required | Meaning |
|---|---|---|
| `name` | yes | 1-64 letters, digits, `-`, `_` or `.`; unique. It becomes the alert's `alertname`. |
| `sql` | yes | A read-only query. It must use `{start}` and `{end}`, the window's bounds in unix nanoseconds (the unit of `start_unix_nano` and `ts_unix_nano`). |
| `above` / `below` | one of them | A breach is `value > above` or `value < below`. |
| `window` | yes | How far back each evaluation looks: `30s`, `5m`, `1h`, `7d`. |
| `every` | no (`1m`) | How often the rule runs. A window ends on each multiple of `every`, in UTC. At least `1s`, and no longer than `window`: spans between two windows would never be read. |
| `cooldown` | no (= `window`) | After a group fires, a new breach of that group waits this long. |
| `group_by` | no | The columns that name a group (alias them with `AS`). Each becomes an alert label. |
| `severity` | no (`warning`) | The `severity` label. |
| `labels` | no | More labels on every alert of the rule. |
| `summary` | no | The `summary` annotation. `{value}` and `{<group column>}` are filled in. |
| `webhook` | no | Where alerts go. Without one, a breach is logged and recorded in the store only. |

A webhook has these keys. Unknown keys are refused.
- `name`.
- `url`: `https://`, with no `user:password@`. Plain `http://` is accepted only for a receiver
  on the same machine (`localhost`, `127.0.0.0/8`, `[::1]`), because it carries the alert and
  every header in the clear. `allow_insecure: true` lifts that restriction for one webhook.
- `secret_env`.
- Optional: `timeout_secs` (default 10), `headers`, `ca_file`, `client_cert` + `client_key`
  (mTLS), and `jurisdiction`, a label for the
  [egress ledger](./CONFIG.md#outbound-calls---offline---egress-allow).

[`examples/monitors.yaml`](../examples/monitors.yaml) has five rules:
- cost per session;
- judge pass rate per judge;
- p95 latency per model;
- error rate per model;
- calls with no price.

## When a rule fires

- **Once per breach.** A group fires when its value first crosses the threshold, and not again
  while it stays across, however long that is. It resolves when its value comes back, or when it
  is gone from the result.
- **No row is no breach.** A group missing from the result is not breaching. A `NULL` value is no
  data. A rule that needs a minimum sample says so with `HAVING COUNT(*) >= n`.
- **The cooldown damps a flapping value.** A breach that starts within `cooldown` of the group's
  last fire waits. If it is still breaching when the cooldown ends, it fires then, once.
- **Groups are independent.** A rule grouped by model fires per model.
- **At most 10,000 groups** are read per evaluation. A query that returns more is logged, and the
  rest are not read. A firing group among the unread ones stays firing: a truncated evaluation
  never resolves a group it did not see.

## Before you enable a rule: `evald monitor test`

```console
$ evald monitor test rules.yaml --since 30d --data-dir ./evald-data

evald monitor test: 2 rules over the last 30d (2026-10-15T09:00:00.000Z to 2026-11-14T09:00:00.000Z)

session-cost  (above 5, window 1h, step 5m, cooldown 1h)
  fired 3 times over 8640 windows; values 0.01 .. 12.4
    2026-10-20T04:05:00.000Z  {session=7f3a}  peak 12.4  resolved 2026-10-20T05:10:00.000Z
    ...

judge-pass-rate  (below 0.8, window 6h, step 15m, cooldown 6h)
  never fired: values 0.86 .. 0.97 over 2016 of 2880 windows (below 0.8)
```

The test replays each rule exactly as `serve` would have run it: same windows, same decisions.
Nothing is sent and no state is written. It answers three questions:
- **When would it have fired?** Each breach is listed with its peak and when it resolved.
- **How far is the threshold?** A rule that never fired shows the range of values it saw.
- **Does the query match anything?** `no rows in any of N windows` means a filter matched
  nothing. This is the rule that would never have fired, and you would never have known.

- `--step 1h` evaluates less often than each rule's `every`, for a quick look at a long range.
  The windows stay the rule's.
- `--json` prints every breach of every rule.
- A backtest evaluates at most 200,000 windows per rule.

The test opens the data directory. Run it against a copy or a backup while `serve` runs, as
for `eval run` ([OPERATIONS.md § Backup & restore](./OPERATIONS.md#backup--restore)). Or ask
the running server: with `--mcp-allow-writes=monitors`, its MCP tool `monitor_test` backtests
rules on the live store, at most 5,000 windows across all the rules
([API.md](./API.md#write-tools-and-their-scopes)).

## Delivery

The body is [Alertmanager's webhook payload](https://prometheus.io/docs/alerting/latest/configuration/#webhook_config)
(`"version": "4"`): a receiver written for Alertmanager's webhook reads it as it is. One body
holds a rule's alerts of one status from one evaluation, at most 100 of them.

```json
{
  "version": "4",
  "status": "firing",
  "receiver": "oncall",
  "groupLabels": {"alertname": "session-cost"},
  "alerts": [{
    "status": "firing",
    "labels": {"alertname": "session-cost", "session": "7f3a", "severity": "warning"},
    "annotations": {"value": "12.4", "threshold": "above 5", "window": "1h",
                    "summary": "session 7f3a spent $12.4 in the last hour"},
    "startsAt": "2026-10-20T04:05:00.000Z",
    "endsAt": "0001-01-01T00:00:00Z",
    "fingerprint": "b7d224b90eb99d93"
  }]
}
```

A resolved alert carries the same `fingerprint` and `startsAt`, and `endsAt` set to when it
ended.

Each request carries three headers:

| Header | Value |
|---|---|
| `X-Evald-Signature` | `t=<unix seconds>,v1=<hex>`: HMAC-SHA256, under the secret, of `<t>.<body>` |
| `X-Evald-Delivery` | The notification's id. It is the same on every retry. |
| `X-Evald-Event` | `firing` or `resolved` |

**Check the signature** before you trust a body. Recompute the HMAC over the timestamp, a `.`
and the raw body bytes. Compare in constant time. Refuse a `t` more than a few minutes from your
clock, so a recorded request cannot be replayed:

```python
import hashlib, hmac, time

def verify(secret: bytes, header: str, body: bytes, tolerance: int = 300) -> bool:
    fields = dict(part.split("=", 1) for part in header.split(","))
    t, sig = int(fields["t"]), fields["v1"]
    want = hmac.new(secret, f"{t}.".encode() + body, hashlib.sha256).hexdigest()
    return abs(time.time() - t) <= tolerance and hmac.compare_digest(want, sig)
```

**Retries.**
- Delivery runs on a schedule of its own, beside the evaluations. A receiver that takes its full
  timeout delays only the deliveries behind it, never a rule.
- A response other than 2xx, or no response, is retried under the same `X-Evald-Delivery`.
- The first retry waits the rule's `every` (at most 30 s). Each wait doubles, up to an hour.
- **Order is kept per webhook.** A notification waiting to be retried holds back the later
  ones, so a receiver never sees an alert resolve before it fired.
- A notification still undelivered after 24 hours is dropped and logged at `error`.
- A receiver that has already seen a delivery id can drop the copy.

**The secret** is read from `secret_env` once, at startup, and must be at least 16 bytes. It is
never logged or written to disk. A rule naming a webhook whose variable is unset stops `serve` at
startup.

**The egress door.**
- Delivery goes through the same door as a judge call ([CONFIG.md § Outbound calls](./CONFIG.md#outbound-calls---offline---egress-allow)).
  - Under `--egress-allow` the webhook's host must be on the list. The connection is pinned to
    the address that passed, no proxy variable is followed, and a redirect is not followed.
  - A webhook on this machine (`localhost`, `127.0.0.0/8`, `[::1]`) never goes through
    `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY`, with or without the list.
  - Under `--offline`, nothing is sent.
- A webhook the door refuses stops `serve` at startup, naming the flag.
- Every attempt is in the egress ledger (`evald egress report`, purpose `monitor`).

**The build.**
- Delivery needs `--features webhook`, and so does `docker build --build-arg FEATURES=webhook`.
- The default build has no HTTP client ([OPERATIONS.md § Security posture](./OPERATIONS.md#security-posture)).
  - It evaluates rules, records breaches and logs them.
  - It refuses at startup a rule that names a webhook, rather than dropping that rule's alerts.

## Restarts and history

- **State** is in `monitors.redb` in the data directory:
  - each rule's groups (firing since, last fired);
  - every notification not yet delivered.
- **One transaction per evaluation.** An evaluation writes its new state and the notifications
  it decided in a single transaction. A crash keeps both or neither.
- **After a restart:**
  - a breach that was firing is not fired again;
  - a notification not yet delivered is sent, under its id;
  - a rule evaluates the current window and does not replay the time it was down
    (`evald monitor test` does that).
- **Removing a rule** from the file forgets its state. If it was firing, its alerts are not
  resolved at the receiver, and a warning says so.
- **History is in the store.** Each fire and resolve is a span of service `evald.monitor`, one
  trace per breach:

  ```sql
  SELECT attr(raw_attributes_json, 'evald.monitor.name') AS monitor,
         attr(raw_attributes_json, 'evald.monitor.status') AS status,
         attr(raw_attributes_json, 'evald.monitor.value') AS value,
         start_unix_nano, end_unix_nano
  FROM spans WHERE service_name = 'evald.monitor'
  ORDER BY end_unix_nano DESC
  ```

  A `resolved` span covers its breach, from when it fired to when it ended.
- **These spans have no error status,** so a rule counting error spans does not count its own
  alerts. A rule over all spans should still exclude evald's own, with
  `COALESCE(service_name, '') NOT LIKE 'evald.%'`. The `COALESCE` matters: a span sent with no
  service name has `service_name` NULL, and `NULL NOT LIKE …` is NULL, so the plain form leaves
  it out.
