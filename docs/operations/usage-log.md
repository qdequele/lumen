# Usage log & multi-tenant metadata

When `[auth]` is enabled, every request writes a row to the `usage_log`
table: token counts, cost, status, the model that actually served the
request, and metadata - never message content. Prompts and responses are
never logged, by default and in the usage log alike.

## The `route` column

`model` is the id the client requested and `model_used` the foundation model
that served. When the requested id is a [virtual model](../virtual-models.md),
the nullable `route` column (migration `0010`) also records the path the
request took, for example `acme/chat>acme/chat-eu>mistral-large`: the same
value as the `x-lumen-route` response header. It is `NULL` for a direct call
to a foundation model and for rows written before the column existed.

## Never on the request path

Usage-log writes never block a request. Each accounted call pushes an entry
onto a bounded async channel (`usage_channel_capacity`); a separate batched
writer task drains it and writes to the database in batches
(`usage_batch_max` entries, or at least every `usage_flush_ms`). If the
channel is ever full, an entry is dropped rather than backpressuring the
request path, and `lumen_usage_log_dropped_total` increments so the drop is
visible on [`/metrics`](metrics.md).

A batch the database refuses (a transient `SQLITE_BUSY`, say) is retried
once, 250 ms later. The insert is one transaction, so the retry cannot
duplicate rows. A batch that fails twice is discarded, not retried forever
against a sick database, and every row of it is added to the same
`lumen_usage_log_dropped_total`. That counter therefore covers both ways a
row can be lost: the channel was full, or the database refused its batch
twice. The server log tells them apart: the second case logs
`usage-log batch write failed twice; the batch is discarded` with the row
count.

A request usually has one row. It has more when an upstream call was sent and
not answered, or was only partly completed, before another one served the
request: each such call has its own row (status `504`, `499` or its error
status) with the model and the provider called, so `GET /admin/usage` counts
it as well. See
[Token accounting](token-accounting.md#how-estimation-works).

A request refused at admission (`402`, `429`, or `400` over the key's whole
`tpm_limit`) has a status-only row, for the first **60 refusals a minute of
each key**. The rest are only counted, in
`lumen_usage_refusals_unlogged_total`: a client looping on refusals must not
crowd served requests out of the log. Refusal counts from this log are
therefore a minimum for such a key.

Rows age out on their own: an hourly task purges `usage_log` rows older than
`retention_days` days. It deletes oldest first, 5000 rows per statement, so
a large backlog never holds the SQLite write lock long enough to stall the
usage writer or the budget flush; if a statement fails, the rows already
purged stay purged and the next run carries on. `retention_days = 0` is
refused at config validation while `[auth]` is enabled. The purge task also
treats 0 as "do not purge": a reload that turns auth off and leaves the
window at 0 skips the purge instead of deleting every row.

## Querying it over HTTP

`GET /admin/usage` (master-key gated, like every `/admin/*` route) returns
aggregates over these rows - filtered by key, budget group (ADR 009),
model, provider, capability and time window, grouped by the dimension you
choose. Every row carries the key's `group_id` at admission (refusal rows
included), so per-pool reporting covers refused traffic too. Because rows arrive
through the bounded channel above, requests from the last flush interval
may not be visible yet. See
[Keys, quotas & budgets](keys-budgets.md#usage--spend-reporting-get-adminusage).

## Exporting raw rows: `GET /admin/usage/export`

`GET /admin/usage` aggregates over one dimension at a time. A control plane
building its own multi-dimensional view (per-tenant AND per-model AND
per-day, say) needs the underlying rows instead of a fixed aggregate shape
(ADR 010). `GET /admin/usage/export` returns them directly, cursor-paginated,
master-key gated like every other `/admin/*` route.

Query parameters (all optional, unknown parameters are rejected with 400
`LM-1001`):

| Parameter | Meaning | Default |
|-----------|---------|---------|
| `since` | Window start (inclusive): unix seconds or RFC3339. | 24 hours before `until` |
| `until` | Window end (inclusive): unix seconds or RFC3339. | now |
| `cursor` | Return rows with `id` strictly greater than this. | start of the window |
| `limit` | Page size, 1 to 10000. | 1000 |

The response shape:

```json
{
  "since": 1785600000,
  "until": 1785686400,
  "rows": [ { "id": 1042, "key_id": "...", "model": "...", "...": "..." } ],
  "next_cursor": 1043
}
```

`since` and `until` are the EFFECTIVE window for this call: either what the
caller passed, or the resolved default (24 hours before `until`, `until`
itself defaulting to "now"). Each row has the same columns as the
`usage_log` table (id, key_id, group_id, model, model_used, route, provider,
capability, token/media/cache counters, cost, latency, status, metadata,
ts). As with every other usage surface, rows never carry prompt or response
content, only accounting fields.

Pagination is by primary key, not offset, so an export cannot skip or repeat
a row when new requests land mid-export: keep requesting with `cursor` set
to the previous page's `next_cursor` until `next_cursor` comes back `null`,
which signals the window is exhausted. A full page is not by itself proof
that more data exists; the exhausted signal is always a `null` cursor, even
if that means one extra call returning zero rows at the very end.

**End a scheduled window in the past.** A row is stamped when its request
ends and written up to `usage_flush_ms` later (longer while the writer has a
backlog), so a window that ends "now" can miss its last rows, and the next
window starts after them. Contiguous windows should end at least a minute ago,
or overlap and be deduplicated on `id`.

**`cost` is the provider cost.** It excludes bandwidth, which is charged to
the key's and group's spend and writes no row, and it is 0 for a request
served with a team's own provider key. For what a budget has spent, read the
key or the group; for the Lab's bill, the usage events
([Lab integration](lab-integration.md)).

**Pin the window explicitly when paginating.** With no explicit `since`/
`until`, both default relative to "now" and are recomputed independently on
every call - so a multi-page export that never passes `since`/`until` is
filtering each page against a window that keeps sliding forward while it
pages through. Read `since` and `until` off the FIRST response and pass
those same two values back on every subsequent page, instead of relying on
the defaults again; this is exactly why the response echoes them.

`limit` is capped at 10000 per page; a request above the cap is rejected
(400) rather than silently clamped, so a caller always knows the page it got
back was the size it asked for.

```bash
curl -s -H "Authorization: Bearer $LUMEN_MASTER_KEY" \
  "http://localhost:8080/admin/usage/export?since=2026-08-01T00:00:00Z&limit=500"
```

## `x-lumen-metadata`

Clients may attach a per-request metadata header, canonically
`x-lumen-metadata` (alias `cf-aig-metadata`, for drop-in compatibility with
Cloudflare AI Gateway clients). The value is a flat JSON object of
string/number/bool values, bounded so log records and memory stay bounded:
at most 16 keys, each key at most 64 bytes, each value at most 256 bytes,
and the whole header at most 4 KiB.

The full (bounded) object is attached to structured logs and stored in the
`usage_log` `metadata` column for later filtering. It is opaque - LUMEN
never parses it for meaning or PII - and it is logged, so it must never
carry secrets or prompt content.

Missing, malformed, oversized or wrong-typed metadata never fails the
request: it is dropped with a log line and a `lumen_metadata_rejected_total`
increment, and the call proceeds normally. See
[ADR 002](../adr/002-request-metadata-header.md).

## Prometheus label allowlist

Only keys listed in `telemetry.metadata_labels` become Prometheus labels on
the token/media counters; every other key stays logs-only:

```toml
[telemetry]
metadata_labels = []              # e.g. ["team", "env"]
```

The default is empty, which means client-supplied metadata can never mint a
single new Prometheus time series - metric cardinality is a deliberate,
operator-bounded decision, never a client-driven one. An allowlisted key
absent from a given request gets the label value `""`. Keep the value sets
you allowlist bounded: every distinct combination of allowlisted values is
its own time series.

## Multi-tenant recipe

Send org/team/project identifiers in the metadata header, allowlist the
keys you want to slice by, and query per tenant on `/metrics`. With `[auth]`
enabled, requests also need a virtual key:

```bash
curl http://localhost:8080/v1/chat/completions \
  -H "Authorization: Bearer $LUMEN_KEY" \
  -H 'content-type: application/json' \
  -H 'x-lumen-metadata: {"org_id":"acme","team_id":"rag","project_id":"docs-chat"}' \
  -d '{"model":"openai/gpt-4o-mini","messages":[{"role":"user","content":"hi"}]}'
```

```toml
[telemetry]
metadata_labels = ["org_id", "team_id", "project_id"]
```

Tokens per organization over the last 24 hours:

```promql
sum by (org_id) (increase(lumen_tokens_total{org_id!=""}[24h]))
```

The `monitoring/` rig's `traffic.py` script simulates exactly this pattern
across several tenants and its dashboard has a dedicated multi-tenant panel
row - see `monitoring/README.md`.

## Disconnect accounting

A client that disconnects mid-stream is not a gateway failure and must not
be recorded as a fake success. The request's accounting settles at `499`
(`LM-6001`) instead: `usage_log.status` and the
`lumen_request_duration_seconds{status="499"}` sample both reflect the
disconnect, kept out of both the `internal`-error class and the `5xx`
status class so a client hanging up never inflates internal-error alerts.
See [Error codes](../errors.md).
