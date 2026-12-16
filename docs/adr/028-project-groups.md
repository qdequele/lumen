# ADR 028 - Project groups: two levels under a lease

- Status: Accepted
- Date: 2026-12-16
- Builds on: ADR 009, ADR 015, ADR 018, ADR 020, ADR 022
- Supersedes: ADR 020 section 1 (depth), section 3 (team provider keys) and
  the lease rule of the ADR 015 amendment 2026-11-20 (Lab alerts) where they
  disagree with this ADR; ADR 022 section 1 (one document per account) and
  section 3 (resolution by account)

## Context

On the hosted gateway each Lab team has one top-level group, its lease
(`lab-<account id>`, `account_ref` = the team's UUID), and sub-groups nest
one level under it (ADR 020). The Lab is introducing **projects**: a team has
several, and each must get a Gateway of its own: its own keys, pools, team
provider keys (BYOK), virtual models, usage and an optional spend cap. All
the projects of a team still draw on the one team lease.

A project is therefore a level between the lease and the team's pools.
Nobody uses the hosted product yet, so no hosted data has to migrate.
Self-hosted Lumen without the Lab (no `account_ref`, groups used freely)
must keep working exactly as before.

## Decision

### 1. Depth: at most three levels

```
lab-<account>          top level: the team's lease          account_ref = team uuid
  <project group>      created by the Lab, one per project  project_ref = project uuid, optional cap
    <pool>             a team's own pools inside a project
```

- A group may have a parent. A parent may itself have a parent only when
  that grandparent is top-level. So a chain is at most three groups deep:
  root, middle, leaf. Without a middle level nothing changes (root and
  sub-group, ADR 020).
- `budget_groups` gains `project_ref TEXT NULL` (migration 0023, indexed).
  A `project_ref` must be a UUID wherever it enters (a group creation body,
  the `?project_ref=` listing filter, the header), else `400 LM-1001`: any
  other value could never be reached by a project-scoped call. It is stored
  and matched in canonical lowercase, like `account_ref`.
- A **project group** is a group with `project_ref` that is a direct child
  of a top-level group with an `account_ref`. Creating a group with
  `project_ref` anywhere else is `400 LM-1001`. A live project group is
  unique per `(account_ref, project_ref)`.
- Children of a project group (**pools**) copy `account_ref` and
  `project_ref` on their own row, as sub-groups copy `account_ref` today.
  `project_ref` in the body of a pool is refused: it is inherited.
- `project_ref`, like `parent_id`, never changes (`PATCH` with it is
  `400 LM-1001`). The other ADR 020 rules apply at every level: a group with
  live children cannot be deleted, `account_ref` and the bandwidth rate are
  refused on any group that has a parent.

### 2. Admission, settlement, refunds

`admit` checks the key, its own group, then every ancestor, nearest first:
at most two hops, each the existing lock-free reserve. A refusal at any
step unwinds every earlier reservation, the RPM and TPM windows included.
`settle` and `Drop` apply or refund along the same chain. The chain is
reached through the existing set-once parent links (`OnceLock`), so the hot
path stays lock-free and allocation-free; a key in a two-level chain pays
one more empty-cell check than today.

Refusal scopes (all `LM-4001`, 402; only the message changes):

| Refused at | Scope | Message |
|---|---|---|
| the key | `Key` | budget exceeded for this key |
| the key's own group | `Group` | budget exceeded for this key's group |
| a middle ancestor (the project group of a pool) | `ProjectGroup` (new) | budget exceeded for this key's project group |
| the top-level group (the lease) | `ParentGroup` | budget exceeded for this key's parent group |

`ParentGroup` keeps meaning "the top-level group", so the Lab's "out of
credits" mapping is unchanged. A missing link anywhere in the chain fails
closed with `500 LM-5001`, as in ADR 020 §4. A chain longer than three in
memory (an out-of-band DB edit, a cycle) is refused the same way: the walk is
bounded and never loops.

This fail-closed rule covers the ancestor links (a group to its parent, a
parent to the top-level group). The first link, a key to its own group,
keeps its earlier behaviour: a key whose `group_id` is not in memory is
served without pool enforcement, with a warning (ADR 009, Consequences,
"Known admin-plane race"; ADR 020 §4 contrasts the two).

### 3. Team provider keys follow the project

BYOK provider keys and settings (`group_provider_keys`,
`group_provider_settings`) resolve through the key's **project group** when
the key's group carries a `project_ref` (the project group itself or one of
its pools), else through the top-level group as before. The BYOK admin
routes accept a top-level group or a project group; a pool, or a middle
group that is not a project group, stays `404 LM-1003`.

The bandwidth rate is still read from the top-level group, and the charge
lands on every group of the chain.

### 4. Virtual models per project

`account_virtual_models` is keyed by `(account_ref, project_ref)`, with
`project_ref = ''` for the account-wide document of ADR 022. A key whose
group carries a `project_ref` resolves its project's document; any other key
of an account resolves the account-wide one as before. The two never mix: a
project key does not see account-wide models. The migration rebuilds the
table (SQLite cannot change a primary key in place). In memory, a project's
compiled table lives in the same map under `<account>/<project>`; the
composite is computed once per group, so the request path adds no
allocation.

A project's document lives with its project group. Without a live project
group, the project-scoped virtual-model routes answer `404 LM-1003`, reads
and writes alike, as a project-scoped group create does. Deleting the
project group drops the document: the row is emptied (the empty document
and the hash of a project that never wrote one) under a new generation, so
this process and every other one sharing the database drop the models (a
removed row would never reach the refresher of another process). A project
group recreated for the same project starts empty.

### 5. Admin scoping by project

New header `X-Lumen-Project-Ref`, valid only with `X-Lumen-Account-Ref`
(alone, or not exactly one UUID, it is `400 LM-1001`). With it, every scoped
call sees and writes only objects whose group carries that `project_ref`:
group lists and reads, key lists and reads, writes to keys and groups, the
usage report and export, BYOK and virtual models. A foreign id answers the
usual `404 LM-1003`.

- `POST /admin/groups` under a project scope: without `parent_id` the group
  is created under the project's project group (`404 LM-1003` when the
  project has none); with `parent_id` the parent must be in the project.
  `project_ref` in the body is refused: a project scope cannot create a
  project group or a top-level group.
- Under a project scope the project group itself is read-only: `PATCH`,
  `DELETE` and `grant` on it are `403 LM-4005`. Its cap is the Lab's to set
  with the account scope alone. BYOK writes on it are allowed: they are the
  project's provider keys.
- Without the project header the account scope behaves exactly as today.
  The Lab uses it to manage the lease and to create project groups
  (`POST /admin/groups` with `parent_id` = the lease and `project_ref`).

### 6. Lab alerts

Budget alerts (ADR 015 amendment 2026-11-20) are emitted for keys and for
every group that has a parent: project groups and pools. The top-level lease
still never emits one: the Lab tracks the team's balance. A refusal at the
project group raises its `budget.exhausted`. A budget alert about a project
group, a pool, or a key in either names the project in a top-level
`project_id`, next to the lease's `account_id`, as billing events do.

### 7. Billing events

`account_id` stays the top-level group's `account_ref`. A key whose group
carries a `project_ref` adds `project_id` to its `usage.recorded` event. The
Lab-owned event schema forbids unknown properties; it declares `project_id`
(the envelope needs it or `account_id`), and a test fails if a re-vendored
copy stops declaring it.
`usage_log.group_id` keeps recording the key's own group.

## Invariants

1. **The lease always binds.** Every request of a key under a lease is
   reserved against it; nothing skips the top-level group.
2. **A project cap can only narrow.** It is one more reservation on the
   chain, never a replacement for the lease.
3. **Nothing a team can write raises spend above the lease.** A team writes
   pools and keys inside its project; a pool's cap, a key's cap and a
   project's cap are all checked in addition to the lease.
4. **Isolation between the projects of one account** is enforced by
   `admin_scope`: under a project scope every read and write is filtered by
   `project_ref`, and every foreign id is the unknown-id 404.

## Consequences

- One migration (0023): a column, an index, and the rebuild of
  `account_virtual_models`. Additive for groups; existing account-wide
  documents keep `project_ref = ''`.
- One new message scope under the existing `LM-4001`; no new error code.
- The Lab must send `X-Lumen-Project-Ref` on every project-scoped call, create
  one project group per project, and accept `project_id` in its event
  schema (it does).

## Alternatives considered

- **Depth one, sub-groups tagged with `project_ref` for scoping only.** No
  per-project BYOK, virtual models or cap. Smaller, but the projects would
  share providers and models across the team, which defeats the point of a
  Gateway per project.
- **Arbitrary depth.** No use case, and an unbounded walk on the request
  path. Three levels keep admission at a fixed, bounded chain.
