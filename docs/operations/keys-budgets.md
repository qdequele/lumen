# Keys, quotas & budgets

Auth is **off by default**: with `[auth].enabled = false` the gateway is an
open proxy, with no database at all. Turn it on to get virtual keys, hard
budgets and RPM/TPM quotas.

## Enabling

```toml
[auth]
enabled = true
db_path = "lumen.db"   # SQLite file, created if missing
```

When enabled, the `LUMEN_MASTER_KEY` environment variable is **required**:
64 hex characters (32 bytes). It serves two roles - the bearer token of the
`/admin/*` API, and the AES-256-GCM key that seals provider keys stored at
rest. It is never logged and never stored.

## What you get

With auth on, every `/v1/*` request is checked against a **virtual key**:

- **Virtual keys** are stored only as BLAKE3 hashes; the plaintext is
  returned exactly once, at creation, and never again.
- **Hard budgets** (`budget_max`, in USD) and **RPM/TPM quotas**
  (`rpm_limit`, `tpm_limit`) are enforced **in memory, before any upstream
  call** - a rejected request never spends and never reaches a provider.
- The database is **never on the request path**. Budget spend is flushed
  from memory to SQLite on `flush_interval_ms` (default 10000). While the
  process is running, enforcement itself lives in memory ahead of the
  flush, so budget overruns cannot occur. A crash loses at most that much
  *accounting*; after a restart, budgets reload from the last persisted
  state, so unflushed usage lost in a crash can permit spend beyond the
  intended budget until the gap closes.
- That database is the **only copy** of the key hashes, stored provider
  keys, budget state and usage ledger: see
  [Backups](deployment.md#backups) for how not to lose it, and
  [Scaling and high availability](deployment.md#scaling-and-high-availability)
  for why in-memory enforcement means one instance in v1.

## Refusals

| Code | HTTP | Cause |
|---|---|---|
| `LM-4001` | 402 | Hard budget exhausted - the key's own budget or its [budget group](#budget-groups)'s shared pool. Same code for both; the message text says which scope refused. |
| `LM-4002` | 429 | Requests-per-minute quota exceeded. |
| `LM-4003` | 429 | Tokens-per-minute quota exceeded. |
| `LM-4004` | 401 | Missing or invalid virtual key - deliberately unspecific: unknown, disabled and expired keys are indistinguishable, so a caller cannot probe key state. |

See [Error codes](../errors.md) for the full taxonomy.

### What a request reserves

A hard budget holds because every request reserves what it may cost before it
is sent, and is refused (`LM-4001`) when that does not fit. The real cost
replaces the reservation at the end, so the unused part comes back at once.

- **Chat** reserves the input estimate plus the output cap the target is sent
  (`max_tokens` or `max_completion_tokens`, 2048 when there is none), times
  `n`. A small budget goes further when requests set `max_tokens`.
- **A virtual model** reserves its dearest target, since any of them may
  serve, each at its own price and output cap.
- **OCR** reserves the pages the request names, else an estimate from the
  document's size, else, for a document sent as a URL, 50 pages
  (`server.ocr_remote_document_pages`, see [OCR](../ocr.md)).
- **Images** reserve the price of the requested size for each image, the input
  estimate (its images at `cost_per_1m_image_input`) once per upstream call,
  and an output allowance per image ([Images](../images/generation.md)).
- **Decisions** reserve the input estimate and, on a model that sets
  `cost_per_1m_decision_output`, 16 output tokens per question plus 4 per
  option or level.
- **Rerank through a `remap`** reserves the questions the template asks about
  every document, not only the query and the documents.
- **Team provider keys**: a request only they can serve reserves nothing. With
  the group's platform `fallback` on, the platform's cost is reserved, because
  a team key can be refused at any time, and the request settles at $0 when a
  team key served it. A group with no budget left can therefore use its own
  keys only with the fallback off.

The reservation is an estimate: a model that writes past 2048 tokens with no
cap, or a request that was sent to several targets, can cost more. That
request is settled at its real cost and the next one is refused.

## Bootstrapping the first key (CLI)

On a fresh deployment there is no usable client key yet, and the admin API
requires a running server. `lumen keys` closes that loop: it runs **offline**,
straight against the SQLite file at `auth.db_path` - no server needed.

```bash
export LUMEN_MASTER_KEY=<64 hex chars>   # same gate as the /admin API
lumen keys create --config config.toml --name team-search \
  --budget-max 50 --rpm-limit 60 --tpm-limit 100000
lumen keys list --config config.toml
```

`keys create` prints the record plus the **one-time plaintext key** as a JSON
object on stdout (the same shape as `POST /admin/keys`, shown below) and never
logs it. `--budget-max`, `--rpm-limit`, `--tpm-limit` and `--expires-at` are
optional, exactly like their JSON counterparts; `keys list` prints the records
only (no hashes, no plaintext).

If the server is already running, `keys list` is safe, but a key created by
the CLI only joins the live in-memory key table at the next restart or config
reload - prefer `POST /admin/keys` against the running server in that case.

## The admin API

Every route under `/admin/*` is mounted only when `[auth].enabled = true`,
and every route is gated by the master key (`Authorization: Bearer
<LUMEN_MASTER_KEY>`). Changes apply to the database and the in-memory state
together, so they take effect immediately with no restart.

| Method | Path | Purpose |
|---|---|---|
| `POST` | `/admin/keys` | Create a virtual key. |
| `GET` | `/admin/keys` | List active keys (records only - no hashes, no plaintext). `?include_deleted=true` adds tombstones; `?external_ref=...` filters; `?limit=` and `?cursor=` [page it](#paging-the-listings). |
| `PATCH` | `/admin/keys/{id}` | Adjust budget/limits, or enable/disable a key. |
| `DELETE` | `/admin/keys/{id}` | Soft-delete a key (tombstone; stops authenticating immediately). |
| `POST` | `/admin/keys/{id}/rotate` | Mint a new secret for an existing key (one-time plaintext, identity and spend preserved). |
| `POST` | `/admin/keys/{id}/grant` | Atomically add to a key's budget cap (concurrency-safe top-up). |
| `POST` | `/admin/groups` | Create a budget group - a shared pool member keys draw from. With `parent_id`, a [sub-group](#sub-groups) of a top-level group. |
| `GET` | `/admin/groups` | List active groups. `?include_deleted=true` adds tombstones; `?account_ref=...` filters; `?limit=` and `?cursor=` [page it](#paging-the-listings). |
| `PATCH` | `/admin/groups/{id}` | Adjust a group's name or shared budget (pool spend preserved). |
| `DELETE` | `/admin/groups/{id}` | Soft-delete a group. Refused while it still has active member keys or live sub-groups. |
| `POST` | `/admin/groups/{id}/grant` | Atomically add to a group's shared budget cap (concurrency-safe top-up). |
| `PUT` | `/admin/provider-keys/{name}` | Store a provider API key encrypted at rest. |
| `GET` | `/admin/platform-keys` | List each provider's platform key pool (ADR 019). |
| `POST` | `/admin/platform-keys/{provider}/keys` | Add a key to a provider's platform pool. |
| `PATCH` | `/admin/platform-keys/{provider}/keys/{key_id}` | Enable or disable a platform pool key. |
| `DELETE` | `/admin/platform-keys/{provider}/keys/{key_id}` | Delete a platform pool key. |
| `POST` | `/admin/providers/{name}/check` | Check a provider's live credentials without spending tokens. |
| `GET` | `/admin/usage` | Aggregated usage and spend from the usage log. |

### Budget groups

A **budget group** is a shared pool that several keys draw from
([ADR 009](../adr/009-shared-parent-budgets.md)). The pattern it exists
for: prepaid credits per customer, one key per project of that customer.
Without groups you would chunk the customer's credit across the project
keys and rebalance from outside - racy, and credit strands on idle keys.
With groups: one group per customer, its keys join it, and a top-up is a
single [grant](#granting-budget-top-ups).

Create the pool first:

```bash
curl -s http://localhost:8080/admin/groups \
  -H "Authorization: Bearer $LUMEN_MASTER_KEY" \
  -H 'content-type: application/json' \
  -d '{"name": "acme-corp", "budget_max": 500.0}'
```

`name` is required; `budget_max` (USD) is optional - omit it for an
unlimited pool that only attributes usage. A group has no plaintext and no
hash, so unlike key creation there is **no one-time secret**: the `201`
response is just the record, and `GET /admin/groups` lists the same shape.

```json
{
  "id": "...",
  "name": "acme-corp",
  "budget_max": 500.0,
  "budget_spent": 0.0,
  "created_at": 1752537600,
  "deleted_at": null
}
```

A group carries **budget only**: no group-level RPM/TPM, no `disabled`
flag, no expiry (each member key's own limits still apply; group-level
limits are backlog).

**Membership.** A key belongs to **at most one group**, via `group_id` on
`POST /admin/keys` or `PATCH /admin/keys/{id}`:

```bash
curl -s http://localhost:8080/admin/keys \
  -H "Authorization: Bearer $LUMEN_MASTER_KEY" \
  -H 'content-type: application/json' \
  -d '{"name": "acme-project-search", "group_id": "<group id>", "budget_max": 100.0}'
```

On the patch, `group_id` is **tri-state**: leave the field out and
membership is unchanged, send JSON `null` and the key leaves its group,
send a string and it joins that group. This is the one deliberate
exception to "patch fields cannot clear to NULL" - leaving a group must
not require re-minting the key. A `group_id` naming an unknown or deleted
group is refused with 400 `LM-1001` before anything is written. Key
records expose `group_id` wherever records appear. `lumen keys create`
takes `--group-id <ID>` too, but the group must already exist: there is no
offline `lumen groups` subcommand - create groups through the admin API,
which needs only the master key.

**Enforcement** works exactly like a key budget, one level up:

- **Admission checks both.** The key's own `budget_max` (when set) AND the
  group pool, in memory, before any upstream call. Either refusal is a
  402 `LM-4001`; the message says which scope refused ("budget exceeded
  for this key" vs "budget exceeded for this key's group").
- **Refunds mirror per-key budgets**
  ([ADR 007](../adr/007-accounting-refinements.md)): a request refused at
  admission consumes nothing from either pool, and actual cost settles
  against both on completion.
- **Flush and crash semantics are identical** to key budgets: pool spend
  flushes to SQLite on `flush_interval_ms`, enforcement lives in memory
  ahead of the flush, and a crash loses at most one flush interval of pool
  *accounting*.

Pool spend is the group's own accumulator, never recomputed from its
members: spend a key accrued before joining (or after leaving) is not
moved retroactively.

To top up a customer, raise the cap - pool spend is preserved, and the new
cap binds every member key on its next request, no restart (`name` can be
patched the same way; an unknown or deleted id returns 404 `LM-1003`):

```bash
curl -s -X PATCH http://localhost:8080/admin/groups/<id> \
  -H "Authorization: Bearer $LUMEN_MASTER_KEY" \
  -H 'content-type: application/json' \
  -d '{"budget_max": 1000.0}'
```

A `PATCH` sends an **absolute** cap, so top-ups that can race (an
automated billing flow) should use
[grant](#granting-budget-top-ups) instead - it adds atomically and never
loses a concurrent update.

`DELETE /admin/groups/{id}` is a **soft delete**, like keys, and it is
refused (400) while the group still has active member keys: move them out
(`PATCH` with `"group_id": null` or another group) or delete them first.
Silently dropping members out of pool enforcement would be worse than the
error. The tombstone keeps `usage_log` attribution, and its final pool
spend is flushed on removal.

#### Sub-groups

A group can be split into **sub-groups**
([ADR 020](../adr/020-team-sub-groups.md)): pools of their own that still
draw from the parent. Create one with `parent_id`:

```bash
curl -s http://localhost:8080/admin/groups \
  -H "Authorization: Bearer $LUMEN_MASTER_KEY" \
  -H 'content-type: application/json' \
  -d '{"name": "acme-staging", "budget_max": 20.0, "parent_id": "<group id>"}'
```

A key in a sub-group must fit its own budget, the sub-group's **and** the
parent's. The parent always binds, so a sub-group's cap can only narrow
what its keys spend: a $100 sub-group under a parent with $10 left stops
at $10. A refusal by the parent is `LM-4001` with "budget exceeded for this
key's parent group". The parent's spend includes every sub-group's.
`budget_max` left out makes a sub-group that only attributes usage, still
bounded by its parent.

The rules:

- **Three levels at most** ([ADR 029](../adr/029-project-groups.md)). The
  parent must be a live top-level group, or a live direct child of one; a
  group under a sub-group of a sub-group is 400. A key three levels down
  must fit its own budget and all three groups; a refusal by the middle one
  says "budget exceeded for this key's project group".
- **Projects.** A sub-group of a top-level group that has an `account_ref`
  can carry a `project_ref`: it is then the project group of that project
  (one per project), and its own sub-groups inherit the `project_ref`. A
  project's keys use the project group's team provider keys, not the
  top-level group's. See [Lab integration](lab-integration.md#projects).
- **The parent never changes.** `parent_id` on a `PATCH` is 400. To move
  pools, create a new sub-group and move the keys.
- **Billing is the top-level group's.** A sub-group takes its parent's
  `account_ref` (it cannot set one), is charged bandwidth at the top-level
  group's rate (it cannot set one either) and uses the top-level group's
  team provider keys, or its project group's in a project (its own team key
  routes are 404, except a project group's). A parent with live sub-groups cannot change its
  `account_ref`.
- **Delete sub-groups first.** A parent with live sub-groups cannot be
  deleted.

`GET /admin/groups?parent_id=<id>` lists one group's sub-groups, and every
group record carries `parent_id` (`null` for a top-level group). Usage rows
record the key's own group, so `group_by=group_id` reports per sub-group.

**Attribution.** Every `usage_log` row - successes and 402/429 refusal
rows alike - carries the key's group id (when it has one), so per-customer
reporting includes the traffic the pool refused. `GET /admin/usage`
(below) takes a `group_id` filter and `group_by=group_id`; under that
grouping, rows from ungrouped keys aggregate under an empty group name.

### Lab-linked groups

A control plane such as the Meilisearch Lab marks the groups and keys it owns
with two opaque fields (ADR 015):

- **`account_ref`** on a group (`POST`/`PATCH /admin/groups`): the control
  plane's account id. A key in a group that has an `account_ref` is
  *billable*.
- **`external_ref`** on a key (`POST`/`PATCH /admin/keys`): the control
  plane's key id.

Both are 1 to 128 characters when set, `PATCH` with `null` clears them, and
both are returned by `GET` and filterable on the list routes
(`GET /admin/groups?account_ref=...`, `GET /admin/keys?external_ref=...`).
While `[usage_events]` is configured, `account_ref` must also be a UUID
(`400 LM-1001` otherwise).

With `[usage_events]` on, `PATCH /admin/keys/{id}` with `group_id` and
`PATCH /admin/groups/{id}` with `account_ref` first flush pending spend, so it
is billed to the account in force when it was spent. If that flush fails the
call answers `500 LM-5001` and changes nothing: retry it. A database outage
therefore blocks key moves and `account_ref` changes while billing is on.
See [Lab integration](lab-integration.md) for the billing rule, event format
and delivery.

### Granting budget (top-ups)

`POST /admin/groups/{id}/grant` adds to a pool's cap **atomically**. It
exists for the prepaid-credits flow above: a customer buys credits, and
the billing control plane grants their pool.

```bash
curl -s -X POST http://localhost:8080/admin/groups/<id>/grant \
  -H "Authorization: Bearer $LUMEN_MASTER_KEY" \
  -H 'content-type: application/json' \
  -d '{"amount": 25.0}'
```

The body is `{"amount": <USD>}`, the amount to **add** to `budget_max`;
spend and quota windows are untouched. The `200` response is the updated
group record, the same shape as `GET /admin/groups`. The key half is
`POST /admin/keys/{id}/grant`: same body, same rules, and the `200`
response is the updated key record (the record only - no plaintext,
nothing was minted).

Why not a `PATCH`? A patch sends an **absolute** cap, so two racing
top-ups can lose one: both workers read 500, both add 25, both write 525,
and one customer payment vanishes. A grant is an atomic increment on
**both** sides - `budget_max = budget_max + ?` inside SQLite, a
`fetch_add` on the live in-memory entry - so concurrent grants all land.
Like every admin change it takes effect on the very next request, no
restart.

Three refusals:

- **A non-positive, non-finite or oversized `amount`** (`400` `LM-1001`). Zero and negatives
  are rejected; overflowing literals like `1e999` never even parse; and a
  single grant is capped at `1e12` USD so repeated grants can never sum
  the stored cap toward infinity (which would read back as *unlimited*).
- **Unknown or deleted id** (`404` `LM-1003`), like every other admin write.
- **A capless target** (`budget_max` null, `400` `LM-1001`): there is no cap to raise, and
  silently doing nothing would be worse than the error. Set a cap first
  (`PATCH {"budget_max": ...}`), then grant.

One retry caveat for billing automation: a grant is **not idempotent**. A
call that timed out or disconnected may still have landed in the
database, and blindly retrying would credit the cap twice - verify with
`GET /admin/groups` (or `/admin/keys`) before retrying.

### Create a key

```bash
curl -s http://localhost:8080/admin/keys \
  -H "Authorization: Bearer $LUMEN_MASTER_KEY" \
  -H 'content-type: application/json' \
  -d '{
    "name": "team-search",
    "budget_max": 50.0,
    "rpm_limit": 60,
    "tpm_limit": 100000
  }'
```

`name` is required; `budget_max`, `rpm_limit`, `tpm_limit` and `expires_at`
(unix seconds) are all optional - omit any of them for "unlimited". A blank
`name`, a negative value, or a `budget_max` above `1e12` USD is refused with
400 `LM-1001` naming the field (`0` is accepted: a key that may spend or send
nothing). Group budgets follow the same rule. Names are labels, not
identifiers: two keys may share one, so look keys up by `id`. The
response is the **only place the plaintext key ever appears**:

```json
{
  "key": "sk-lumen-...",
  "id": "...",
  "name": "team-search",
  "group_id": null,
  "budget_max": 50.0,
  "budget_spent": 0.0,
  "rpm_limit": 60,
  "tpm_limit": 100000,
  "expires_at": null,
  "disabled": false,
  "created_at": 1752537600,
  "deleted_at": null
}
```

Store `key` now - it is never shown again. `PATCH /admin/keys/{id}` takes
the same budget/quota fields (plus `disabled`) to adjust an existing key;
fields left out of the patch are unchanged, the same value rules as on
creation apply, and an unknown id returns 404 `LM-1003`.

### Rotate a key (`POST /admin/keys/{id}/rotate`)

A lost or leaked key does not have to be replaced by a new one: rotation
mints a fresh secret for the **same** key record.

```bash
curl -s -X POST http://localhost:8080/admin/keys/<id>/rotate \
  -H "Authorization: Bearer $LUMEN_MASTER_KEY"
```

The response has the exact same shape as creation - the new plaintext in
`key`, shown exactly once, plus the record. Everything else is preserved:
the `id` (so `usage_log` attribution is unbroken), the name, budgets,
accrued spend and quotas. The swap is applied to the in-memory table too,
so the old plaintext stops authenticating on the very next request and the
new one works without a restart. An unknown or deleted id returns 404
`LM-1003`.

### Delete a key (`DELETE /admin/keys/{id}`)

```bash
curl -s -X DELETE http://localhost:8080/admin/keys/<id> \
  -H "Authorization: Bearer $LUMEN_MASTER_KEY"
```

Returns `204 No Content`. Deletion is a **soft delete** by design:
`usage_log` rows reference the key id, so removing the row would orphan the
key's usage history. Instead the row is tombstoned (`deleted_at` is set) and
kept for attribution and audit. A deleted key:

- stops authenticating **immediately** (the in-memory table is updated, no
  restart needed), and never loads again at boot;
- disappears from `GET /admin/keys`; pass `?include_deleted=true` to list
  tombstones (the audit view);
- rejects any further `PATCH`, `DELETE` or rotate with 404 `LM-1003`, like
  an unknown id - it cannot be resurrected by accident.

Retention of the tombstoned rows follows your usage-log retention policy:
they are plain rows in the same database, with no plaintext and no hash
that still authenticates. If you only want to pause a key, use
`PATCH {"disabled": true}` instead - that one is reversible.

### Store a provider key (`PUT /admin/provider-keys/{name}`)

```bash
curl -s -X PUT http://localhost:8080/admin/provider-keys/openai \
  -H "Authorization: Bearer $LUMEN_MASTER_KEY" \
  -H 'content-type: application/json' \
  -d '{"key": "sk-..."}'
```

`{name}` is the provider's configured `name` (as in `[[providers]]`). The
body is `{"key": "<provider api key>"}`; a successful call returns `204 No
Content`. The key is sealed with AES-256-GCM under `LUMEN_MASTER_KEY` before
it touches disk, for providers whose `api_key_env` is unset or empty. The
call pings the hot-reload trigger after sealing the key, so the reloader
re-reads provider keys from the encrypted store (off the request path) and
rebuilds the provider registry - a rotated key takes effect without a
restart. Environment-sourced keys keep precedence over a stored key. See
[Deployment - Hot reload](deployment.md#hot-reload). A key the provider's
kind cannot use (`vertex_ai` and `document_ai` take service-account
credentials) is refused with `400 LM-1001` and not stored.

`{name}` must be a provider the current config document defines; any other
name is refused with 404 `LM-1003` and nothing is stored (a provider added
with `PUT /admin/config/providers/{name}` can take its key right after that
call returns). `DELETE /admin/config/providers/{name}` also forgets the
provider's stored key, so a provider recreated later under the same name
starts without one.

### Check a provider key (`POST /admin/providers/{name}/check`)

Verifies a configured provider's **live** credentials (the ones the routing
table uses right now, so a key just rotated with `PUT
/admin/provider-keys/{name}` is the one checked) without running a chat,
embedding or rerank call. The gateway sends one request to a free,
authenticated endpoint of that provider kind and never an inference route,
so no tokens are spent.

```bash
curl -s -X POST http://localhost:8080/admin/providers/openai/check \
  -H "Authorization: Bearer $LUMEN_MASTER_KEY"
```

```json
{
  "provider": "openai",
  "kind": "openai",
  "key_valid": true,
  "reachable": true,
  "http_status": 200,
  "latency_ms": 142,
  "endpoint": "GET https://api.openai.com/v1/models",
  "detail": "key accepted"
}
```

`key_valid` is a tri-state:

| Value | Meaning |
|---|---|
| `true` | The upstream accepted the credentials. |
| `false` | The upstream rejected them (401/403), or none are configured (then `reachable` is `null`: no request was made). |
| `null` | This check cannot tell: a keyless provider, a kind with no free check endpoint, a rate limit (429), a 404, a 5xx, or an unreachable host (`reachable: false`). |

The verdict is data: the call answers `200` whatever the key's state, so a
rejected provider key is never mistaken for a rejected master key. An
unknown `{name}` is `404` `LM-1003`. The response never contains the key,
and `endpoint` drops any `user:password@` a `base_url` carries. Each check
is capped at 10 seconds.

What each kind probes:

| Kind | Check request |
|---|---|
| `openai`, `groq`, `together`, `fireworks`, `deepseek`, `xai`, `deepinfra`, `mistral`, `vllm` (with a key) | `GET {base_url}/models` |
| `openrouter` | `GET {base_url}/key` (its model list is public, so it would pass any key) |
| `huggingface` | `GET https://huggingface.co/api/whoami-v2`, or `GET {base_url}/models` with a custom `base_url` |
| `cloudflare` | `GET {account}/ai/models/search?per_page=1` |
| `anthropic` | `GET {base_url}/v1/models?limit=1` |
| `cohere` | `POST {base_url}/v1/check-api-key` (reads its `valid` flag) |
| `google` | `GET {base_url}/v1beta/models?pageSize=1` (a 400 `API_KEY_INVALID` counts as rejected) |
| `azure` | `GET {endpoint}/openai/models?api-version=...` |
| `pinecone` | `GET {base_url}/indexes` |
| `vertex_ai` | Mint a fresh OAuth token from the service account (the cache is bypassed) |
| `bedrock` | SigV4-signed `GET /foundation-models` on the region's control plane (`bedrock.{region}.amazonaws.com`, `bedrock-fips.` for a FIPS runtime host, `.amazonaws.com.cn` in China). A VPC runtime endpoint falls back to the public control plane, so from an air-gapped VPC the check reports `reachable: false` |
| `tei`, `ollama`, `nvidia`, `vllm` without a key | Nothing to check: `key_valid: null` |
| `jina`, `voyage`, `mixedbread`, `typesafe`, `perplexity`, `nvidia` / `tei` with a key | No free check endpoint is known: `key_valid: null`, no request |

A passing check proves the credentials **authenticate**, not that inference
will succeed. These still only show up on a real request: an exhausted
quota or credit balance, a model the key is not entitled to, a missing
Bedrock model-access grant, a wrong Azure deployment name, and RPM limits.
For Bedrock, an `AccessDeniedException` on the listing still reports
`key_valid: true` (the credentials authenticated; the IAM policy just lacks
`bedrock:ListFoundationModels`), with a `detail` saying so.

### Usage & spend reporting (`GET /admin/usage`)

Aggregates the [usage log](usage-log.md) per key, budget group, model,
provider or capability - the HTTP query surface over the same rows the
batched writer persists:

```bash
curl -s "http://localhost:8080/admin/usage?group_by=provider&since=2026-07-15T00:00:00Z" \
  -H "Authorization: Bearer $LUMEN_MASTER_KEY"
```

Query parameters (all optional):

| Parameter | Meaning | Default |
|---|---|---|
| `key_id` | Only rows for this virtual key id. | all keys |
| `group_id` | Only rows attributed to this [budget group](#budget-groups) id. | all rows |
| `model` | Only rows for this client-facing model id. | all models |
| `provider` | Only rows attributed to this provider instance. | all providers |
| `capability` | `chat`, `embed`, `rerank`, `decisions` or `systemone`. `decisions` and `systemone` are the same filter and match both: rows written before the rename are stored as `systemone`, newer ones as `decisions`. With `group_by=capability` the old rows still show as `systemone` and the new ones as `decisions`. | all capabilities |
| `since` | Window start (inclusive): unix seconds or RFC3339. | `until` - 24 h |
| `until` | Window end (inclusive): unix seconds or RFC3339. | now |
| `group_by` | `model`, `model_used`, `provider`, `capability`, `key_id`, `group_id`, `status` or `total`. | `model` |
| `limit` | Maximum groups returned, 1 to 1000. | 100 |

The response echoes the effective window and grouping, then one aggregate
per group - request counts split by status class, token totals, the
estimated-vs-upstream split ([ADR 003](../adr/003-token-accounting.md)),
rerank search units, media counts and cost:

```json
{
  "since": 1784073600,
  "until": 1784160000,
  "group_by": "provider",
  "truncated": false,
  "groups": [
    {
      "group": "openai",
      "requests": 1204,
      "requests_ok": 1180,
      "requests_client_error": 20,
      "requests_server_error": 4,
      "tokens_in": 803211,
      "tokens_out": 121408,
      "tokens_total": 924619,
      "estimated_requests": 17,
      "upstream_requests": 1187,
      "search_units": 0,
      "media_count": 3,
      "media_bytes": 402133,
      "cost": 12.41
    }
  ]
}
```

Groups are ordered by cost (highest first) and capped at `limit`; when more
groups matched, `truncated` is `true` and the returned groups are the most
expensive ones. A window that matches nothing is a normal `200` with an
empty `groups` array. Invalid filters, timestamps, `group_by` values or
limits are `400` `LM-1001`.

Two accounting notes:

- **Recent requests may lag.** Usage rows travel through the bounded
  channel and its batched writer (see
  [Usage log](usage-log.md#never-on-the-request-path)), so requests from
  the last flush interval (`usage_flush_ms`, default 2 s) may not appear
  yet - and entries dropped under a jammed channel
  (`lumen_usage_log_dropped_total`) never will.
- **`upstream_requests` counts rows whose numbers are exact**, which
  includes admission refusals (402/429): they consumed zero tokens, and
  zero is exact. `estimated_requests` counts rows whose token counts were
  locally estimated per ADR 003.
- **Provider attribution on refusals.** Rows served by a provider carry the
  provider that actually served them (under a fallback this may differ from
  the primary). Admission-refusal rows (402/429) never reached a provider;
  they carry the requested model's primary provider, so per-provider
  reports still see the traffic that was headed there.

One encoding note: an RFC3339 `+HH:MM` offset contains a `+`, which in a
query string means a space - percent-encode it as `%2B`
(`until=2026-07-15T03:00:00%2B02:00`), or use `Z`/unix seconds.

### Paging the listings

`GET /admin/keys` and `GET /admin/groups` return the whole listing by
default, which is what existing clients expect. A deployment with many keys
can read them a page at a time instead ([ADR 023](../adr/023-admin-listing-pagination.md)):

```bash
# First page: at most 200 keys, oldest first. -i shows the headers.
curl -si -H "Authorization: Bearer $LUMEN_MASTER_KEY" \
  "http://localhost:8080/admin/keys?limit=200"
# X-Next-Cursor: 313736303030303030303a6b65795f...

# Next page: send that value back unchanged.
curl -si -H "Authorization: Bearer $LUMEN_MASTER_KEY" \
  "http://localhost:8080/admin/keys?limit=200&cursor=313736303030303030303a6b65795f..."
```

- The body is the same bare JSON array as the unpaginated listing, in the
  same order (creation time, then id): the pages of a walk, put end to end,
  are the whole listing.
- `X-Next-Cursor` is present while more rows remain and absent on the last
  page. The value is opaque: pass it back as `cursor` without editing it.
- `limit` is 1 to 1000; `cursor` without `limit` reads 100 rows. A `limit`
  of 0 or above 1000, or a cursor the gateway did not issue, is 400
  `LM-1001`.
- Keep the filters (`include_deleted`, `external_ref`, `account_ref`,
  `parent_id`) and the `X-Lumen-Account-Ref` header identical on every page
  of one walk.
- A walk is stable under writes: every row that existed when the walk
  started (and is not deleted meanwhile) is returned exactly once, whatever
  is created or deleted while you page. A row created during the walk
  normally shows up at the end; one created in the very second of the last
  row already returned may be left for the next walk.

## Outbound webhooks for budget events

Everything above is *pull*: a control plane asks LUMEN what happened.
Webhooks are the *push* half (ADR 011), and they exist for one problem in
particular. A hard budget refuses with `402` `LM-4001` the instant the
pool empties, so a prepaid-credits backend that only polls will always
learn about the exhaustion *after* the customer has been refused. A
`budget.threshold` event at 80% is the trigger for an auto-recharge that
lands as a `POST /admin/keys/{id}/grant` before that ever happens.

**Absent by default.** With no webhook configured, LUMEN makes no outbound
call to anything but its providers, and does not even export a
`lumen_webhook_*` metric. Enabling it is a deliberate choice, and it
requires `auth.enabled = true` (every event describes a virtual key or a
budget group).

There are two ways to configure one, and they compose: the admin API for a
control plane, and the config file for a GitOps deployment.

### Creating a webhook through the API

This is the path a billing backend wants: nothing to restart, nothing to
edit on the host. Three calls, all gated by `LUMEN_MASTER_KEY`.

**1. Store a signing secret.** Generate one, keep your copy - LUMEN seals
it and will never hand it back.

```bash
export WEBHOOK_SECRET="whsec_$(openssl rand -hex 24)"

# The secret reaches curl on stdin, never in an argument list (any local
# process can read those), and `jq` builds the JSON so a secret containing a
# quote or a backslash cannot corrupt the body. `printf` is a shell builtin,
# so it does not put the value in the process table either.
printf '%s' "$WEBHOOK_SECRET" | jq -Rs '{secret: .}' |
  curl -s -X PUT http://localhost:8080/admin/webhooks/signing-key \
    -H "Authorization: Bearer $LUMEN_MASTER_KEY" \
    -H 'content-type: application/json' \
    --data-binary @-
```

`204`. The secret is encrypted with AES-256-GCM under the master key
before it touches the disk, exactly like a stored provider key.

**2. Create the webhook.**

```bash
curl -s -X PUT http://localhost:8080/admin/webhooks \
  -H "Authorization: Bearer $LUMEN_MASTER_KEY" \
  -H 'content-type: application/json' \
  -d '{
    "url": "https://backend.example.com/lumen/events",
    "events": ["budget.threshold", "budget.exhausted", "key.disabled"],
    "thresholds": [50, 80, 95],
    "channel_capacity": 1024,
    "timeout_ms": 5000,
    "max_attempts": 5,
    "retry_base_ms": 500
  }'
```

`url` is the only required field; every other one has the default shown
above. Because this route decides where the gateway sends requests, the
receiver must be publicly routable: a `url` whose host is a loopback,
private, link-local (for example the `169.254.169.254` cloud metadata
endpoint), unique-local or other reserved address, a `localhost` name, or a
hostname that resolves to any such address (or does not resolve) is refused
with 400 `LM-1001`. To deliver to an internal receiver, list its host in the
`LUMEN_WEBHOOK_ALLOWED_HOSTS` environment variable (comma-separated; an
entry matches exactly, or as a domain and its subdomains when written
`.suffix`, for example `LUMEN_WEBHOOK_ALLOWED_HOSTS=billing.internal,.corp.example`),
read once at boot. A listed host is accepted without resolving it. The check
runs when the URL is set, not on every delivery, so it does not cover a
hostname re-pointed afterwards or a receiver that answers with a redirect.
The same check applies when `PUT /admin/config/webhooks` or a whole-document
`PUT /admin/config` introduces or changes the `[webhooks]` receiver; a
receiver already in the document (written by the operator on disk) is not
re-checked on unrelated edits. Note that `/admin/config*` remains the most
privileged surface: a provider's `base_url` is not restricted the same way,
so expose it only to callers you would trust with the host. The `200` response is the new state:

```json
{
  "enabled": true,
  "source": "database",
  "settings": { "url": "https://backend.example.com/lumen/events", "...": "..." },
  "signed": true,
  "signing_key_stored": true,
  "updated_at": 1787691194
}
```

The new policy is in force from that moment: the very next request that
crosses a threshold enqueues an event. Delivery itself stays asynchronous
and best-effort, so a full queue or a receiver that stays down past the
retry budget still drops it (see the guarantees below). The settings are
stored, so a restart comes up identically.

**3. Check it.**

```bash
curl -s http://localhost:8080/admin/webhooks \
  -H "Authorization: Bearer $LUMEN_MASTER_KEY"
```

`signed: true` is the field to watch. If it is `false`, deliveries carry no
`x-lumen-signature` and your receiver cannot tell them from anyone else's
traffic.

**Editing** is the same `PUT`: it replaces *every* setting, so send the
whole document rather than a fragment (there is no `PATCH` - a partial
update of a delivery policy is how you end up retrying against a URL you
meant to change). Every field is editable at runtime, `channel_capacity`
included: LUMEN rebuilds the queue and lets the previous sender drain what
it already had.

**Rotating the secret** is another `PUT /admin/webhooks/signing-key`. It
applies to the next delivery attempt, with nothing restarted. Retries of an
event already in flight keep the signature they were created with, so a
rotation never makes a pending retry unverifiable.

**Deleting**:

```bash
curl -s -X DELETE http://localhost:8080/admin/webhooks \
  -H "Authorization: Bearer $LUMEN_MASTER_KEY"
```

Emission stops immediately, and the decision is stored: a `[webhooks]`
block in the config file will *not* quietly re-enable it on the next
reload. `DELETE /admin/webhooks/signing-key` forgets the secret separately.

### Declaring a webhook in the config file

For a deployment where the config file is the source of truth and no
control plane calls the API:

```toml
[webhooks]
url = "https://backend.example.com/lumen/events"
signing_key_env = "LUMEN_WEBHOOK_SECRET"
events = ["budget.threshold", "budget.exhausted", "key.disabled"]
thresholds = [50, 80, 95]
channel_capacity = 1024
timeout_ms = 5000
max_attempts = 5
retry_base_ms = 500
```

`signing_key_env` names the environment variable holding the secret; the
secret itself never appears in the file. A named-but-unset variable with no
stored secret is a **boot error**: a billing integration silently
downgraded to unsigned deliveries is worse than a refused start.

**Which one wins.** Settings written through `PUT /admin/webhooks` are
stored in the database and take precedence over this block, so a runtime
change is not undone by the next reload. `GET /admin/webhooks` reports
`source` as `"database"` or `"config"` so the two are never ambiguous. If
you manage the file, avoid the `PUT` (or expect the file to become
decorative); if you manage the API, the block is just the boot-time
default.

### The events

| Event | Fires when | What a backend does with it |
|---|---|---|
| `budget.threshold` | `budget_spent / budget_max` crosses a configured percentage | Charge the customer, then `grant` |
| `budget.exhausted` | The first `LM-4001` refusal since the subject last had headroom | Alert, upsell, or suspend cleanly |
| `key.disabled` | A `PATCH` disabled a key that was enabled | Mark the key inactive in your registry |
| `key.rotated` | `POST /admin/keys/{id}/rotate` succeeded | Invalidate any cached key material |
| `key.deleted` | `DELETE /admin/keys/{id}` tombstoned the key | Drop the key from your registry |

Both budget events fire for **keys and for budget groups**; the payload's
`scope` says which, and `subject_id` is the id you would pass to the
matching `grant` route.

### Edge-triggering

A threshold fires **once per budget epoch**, not once per request past it.
Cross 80% on Tuesday and every request for the rest of the week is silent.
A grant that buys headroom re-arms the thresholds it drops below: top a
$100 key that has spent $85 up to $300, and 85/300 = 28% re-arms 50% and
80% for the new epoch. A cap *reduction* does not un-fire what already
fired.

`budget.exhausted` works the same way: the first refusal signals, the next
thousand do not, and a grant re-arms it.

One consequence worth planning for: a restart re-arms from the **last
flushed** spend, so an event can legitimately fire twice if the crash
window (`auth.flush_interval_ms`, 10 s by default) swallowed the settle
that first crossed it.

### The payload

```json
{
  "id": "evt_9f2c1b7ad04e4a1c8f3b6e2d5a90c714",
  "event": "budget.threshold",
  "scope": "key",
  "subject_id": "3b14b24efc6dc198000cdf5506ddea6d",
  "subject_name": "team-search",
  "budget_max": 100.0,
  "budget_spent": 82.0,
  "threshold": 80,
  "ts": 1787691194
}
```

Accounting facts only. Never a plaintext key, never client metadata, never
prompt or response content - the same no-content construction as
`usage_log`. `budget_max` is omitted for an uncapped subject, and
`threshold` only appears on `budget.threshold`.

### Verifying a delivery

Every POST carries four headers:

| Header | Meaning |
|---|---|
| `x-lumen-signature` | Hex HMAC-SHA256 of the **exact** request body |
| `x-lumen-event-id` | Unique per *event*, not per attempt |
| `x-lumen-event` | The event kind, so you can route without parsing |
| `x-lumen-timestamp` | The event's own `ts`, which is inside the signed body |

Verify against the raw bytes you received, before any JSON round-trip:

```python
import hashlib, hmac

def verify(raw_body: bytes, header: str, secret: str) -> bool:
    expected = hmac.new(secret.encode(), raw_body, hashlib.sha256).hexdigest()
    return hmac.compare_digest(expected, header)
```

The secret comes from whichever source is configured: the environment
variable named by `signing_key_env` wins when it is set and non-empty, and
the secret stored through `PUT /admin/webhooks/signing-key` fills in
otherwise. No route ever returns it, in any form; `GET /admin/webhooks`
reports the booleans `signed` and `signing_key_stored` and the variable
*name*, exactly as the provider surface reports key presence without key
material.

### Delivery guarantees, and what they are not

**At-least-once while the process lives.** A retryable failure (5xx, 429,
408, or a network error) backs off exponentially with jitter up to
`max_attempts`, reusing the same `x-lumen-event-id` every time. Any other
non-2xx is treated as permanent and not retried - the receiver has said
this event will never be accepted. Nothing is persisted, so a restart
forgets undelivered events.

**Receivers must be idempotent on `x-lumen-event-id`.** Retries, and the
post-restart re-fire described above, both re-send the same id.

**Not an accounting system.** A full queue drops events rather than slow a
request down, and a receiver that stays down past the retry budget loses
them. The spend a budget is enforced on is `budget_spent` on `GET /admin/keys`
and `GET /admin/groups` (and `spent_micro` on `GET /admin/groups/{id}`):
reconcile against it on a schedule and treat webhooks purely as a latency
optimisation over polling. The rows of `GET /admin/usage/export` add up to
less for a group with a bandwidth rate: their `cost` is the provider cost
only.

**Never on the request path.** Detection is a compare on the atomic budget
settle that already happens per request; delivery is a non-blocking
`try_send` into a bounded queue drained by a background task. A dead
receiver cannot add a millisecond to a customer's request.

### Watching it work

| Metric | Meaning |
|---|---|
| `lumen_webhook_queued_total` | Events accepted into the queue |
| `lumen_webhook_sent_total` | Events the receiver acknowledged with a 2xx |
| `lumen_webhook_dropped_total` | Events dropped by a full queue - raise `channel_capacity`, or fix the receiver |
| `lumen_webhook_retries_total` | Failed attempts that were retried |
| `lumen_webhook_dead_total` | Events abandoned (retries exhausted, or a permanent rejection) |
| `lumen_webhook_delivery_seconds` | Wall time of a single delivery attempt |

These series appear the first time a webhook is enabled, not at boot, so a
gateway that never uses them stays quiet on `/metrics` too.

Sustained `dropped` or `dead` means your billing loop is running blind:
fall back to the export route until the receiver is healthy again.

### What a reload can change

A config reload re-resolves the same precedence: a stored row still wins,
so a reload never reverts a `PUT`. When the file block *is* what is in
force, every field is re-applied, and removing the block stops emission.

How a field is applied depends on the field. `url`, `events`, `thresholds`,
`timeout_ms`, `max_attempts` and `retry_base_ms` are retuned in place, on
the queue and sender task already running - so a retarget cannot lose what
is already queued. `channel_capacity` cannot be resized in place, so it
replaces both: new events go to the new queue while the previous sender
finishes delivering the events it had already accepted, then exits. Either
way nothing already accepted is discarded.

The one thing a reload cannot do is see a *new* environment variable: a
running process cannot observe a change to its own environment. Pointing
`signing_key_env` at a variable that was not set when the gateway started
needs a restart, or the sealed-secret route instead.

## Operator notes

Per [`SECURITY.md`](https://github.com/qdequele/lumen/blob/main/SECURITY.md),
protect `LUMEN_MASTER_KEY` and the SQLite database file **together**: either
one alone is not enough to read a stored provider key, but both together
decrypt it. Treat them as a single secret.
