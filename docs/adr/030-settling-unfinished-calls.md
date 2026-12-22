# ADR 030 - Settling calls that did not finish

- Status: Accepted
- Date: 2026-12-22
- Builds on: ADR 003, ADR 004, ADR 005, ADR 009, ADR 015, ADR 018
- Amends: ADR 007 section 1 (what dropping a reservation means), ADR 005
  (retry of a timed-out attempt)

## Context

Admission reserves an estimate and the end of the request settles it. A
request can also end without an answer: the provider refuses it, the gateway
stops waiting, the client leaves, the process stops. A provider bills the calls
it works on, whether or not anybody reads the answer, so what such a request
owes depends on what was sent and how each call ended. This ADR sets the rule
for every outcome, for requests split over several upstream calls included.

## Decision

### 1. What each upstream attempt settles

The gateway records, on the request's accounting, whether an attempt was sent
to a provider **on a platform key**, and how it ended:

| The attempt | Settles |
|---|---|
| was never sent, or could not connect | nothing |
| was answered with an error status, or with a body the gateway cannot use | nothing, except what the provider reported or completed (sections 2 and 3) |
| was sent, and its outcome is unknown: gateway timeout, client gone, cancelled | an estimate, marked `estimated` |
| ran on a team's own key (BYOK, ADR 018) | $0, always |

A connection that breaks before the answer counts as "could not connect": the
HTTP client does not say whether the provider had taken the request.

"Sent" means handed to the HTTP client, which does not say either when the
connection was ready. A connection that is refused, or that runs into the
connect timeout, settles nothing. A call abandoned while its connection is still
being set up (the client leaves, or a first-token or total timeout shorter than
the connect timeout fires) settles its estimate like any call sent. Marking the
call when its body is first read would tell the two apart, but only with a body
the HTTP client cannot replay, and it replays one when a provider closes an
HTTP/2 connection without having processed the request.

The estimate of an unknown outcome never includes output nobody saw. A
customer must not pay for a guess:

- billed by token: the input estimate, plus the output actually observed;
- billed by unit (images, OCR pages, audio seconds, search units): the units
  reserved at admission, since the provider bills those on acceptance.

Every sent attempt is settled on its own, at the price of its own model. A
request that timed out on one target and was answered by a fallback costs
both calls, because the operator pays both. Each settled attempt has its own
`usage_log` row, with the status it ended on (504 for a timeout, 499 for a
client that left). The billing units still count one request.

### 2. Split requests settle the calls that completed

A request the gateway splits (embedding sub-batches, a rerank packed over
several decision calls, several images from a model that makes one per call)
reports each upstream call as it starts and completes. When the request fails,
the completed calls are settled at their reported usage and the calls still in
flight at their estimate, whatever ended the request: how one call failed says
nothing of the others. A call that was never sent is never charged, and nothing
is when the provider could not be reached and answered none of the calls.

### 3. A refusal that reports usage is settled at that usage

When a provider answers `200` with a refusal or a filtered reply and reports
the tokens it billed, the client still gets the error, and the reported tokens
are settled. A generation the provider reports as failed, or an answer the
gateway cannot use, is settled the same way when it carries usage, a chat
stream that opens on the failure included. Such a call may be retried: each one
that reported usage is settled. A chat call is priced as an answered one with
the same usage, tokens read from or written to the provider's cache at their own
prices, and its `usage_log` row has the same breakdown.

### 4. Interrupted chat streams

A stream that ends without an upstream usage report settles its input estimate
plus every kind of output that was observed: content, reasoning, refusals and
tool calls (names and arguments). The output is estimated from the length of
that text, not from the number of frames. Text a translator reads but does not
forward (thinking blocks) counts as observed. The prompt usage a provider
reports at the start of the stream replaces the input estimate.

For chat, the input estimate covers tool definitions and the tool calls of
earlier messages, at admission as at settlement.

### 5. A timed-out attempt is not repeated on the same target

A call that ran into the gateway's first-token, total or read timeout is not
retried on the same target, whether it asked for a whole answer or for a
stream: the first call is still running at the provider, and a second one would
take as long and cost as much. Moving to another target of the chain stays
allowed. A connect timeout is still retried, since the provider never got the
request.

### 6. Shutdown and crash

- **Committed spend is kept apart from reservations.** Keys and groups hold
  two counters: `spent` (committed plus reserved), which admission checks, and
  `committed`, which only a settlement or a bandwidth charge raises and which
  is the only one written to the database. A crash therefore loses at most one
  flush of accounting and never turns a reservation into spend. Admission
  does not touch the second counter.
- **The drain deadline closes what is still open.** After the 30 s drain, the
  gateway closes the remaining connections. Their requests settle as in
  section 1. It then waits, for a few seconds at most, until every open
  accounting record is closed, background token recounts included, and only
  then runs the final budget flush, event delivery and usage-log write.

Requests cut by a shutdown are recorded as 499, as ADR 006 already states.

## Consequences

- A budget can be charged more than its reservation when a request used
  several targets. The next request is the one refused, as for any settlement
  above its estimate (ADR 007).
- A client that sends a request and leaves at once pays for its input. That is
  what the provider charges.
- `usage_log` can hold more than one row for one request. Rows are attempts
  that cost something, plus the one that ended the request.
- Databases written before this change may hold reservations recorded as
  spend by an earlier crash. They cannot be told apart from real spend, so
  nothing is corrected automatically; an operator can compare a key's
  `budget_spent` with its `billed_micro`.

## Amendment 2026-12-22 - what admission reserves

A hard budget holds as well as reservations match the price of the requests
in flight. The reservation is what the request may really be billed:

1. **The dearest target the platform's keys may serve.** Each target of the
   chain is priced at its own model and output cap, and the largest one is
   reserved. A target only a team key can serve (ADR 018, fallback off) counts
   0. With the fallback on the platform's price is reserved whatever the
   team's keys look like at that moment, and the settlement is 0 when one of
   them served. The tokens-per-minute debit is the largest token count of any
   target.
2. **Every completion asked for.** Chat multiplies its output allowance by
   `n`, which must be between 1 and 128 (OpenAI's own limit).
3. **An assumed length for a remote OCR document.** A document sent as a URL
   with no `pages` reserves `server.ocr_remote_document_pages` (50) for the
   budget, instead of the one page it was known to have. 50 covers ordinary
   contracts, reports and papers for about $0.20; the vendors' own limits
   (1000 pages and more) would refuse most requests on a budget of a few
   dollars. A request that names its pages reserves those. The TPM debit and
   the settlement of a call that never answered (section 1) keep the one page
   that is known: neither a rate limit nor a customer pays for the assumption.
4. **A remapped rerank's questions.** A decision model asked to rerank bills
   the template's questions, repeated per document and per criterion, and the
   query once per call. The target computes that estimate from its own packing
   plan (`RerankProvider::expected_tokens`); it is reserved (cost and TPM), it
   is what a call with an unknown outcome settles, and it stands in for a
   count the upstream did not report.

5. **The prices the settlement will use.** An image request reserves the price
   of the size it asks for and the image input price for the image part of its
   input, and counts the input once per upstream call: a provider that makes
   one call per image is sent it in each (`ImageProvider::upstream_calls`). A
   decision request reserves an output estimate, 16 tokens per question and 4
   per option or level, at the decision output price. A call that did not
   finish is settled with the same prices; its unseen output still costs
   nothing.

The reservation stays an estimate. A chat request without a cap reserves 2048
output tokens per completion rather than the model's largest output, and a
chain reserves one target rather than all of them, so that small budgets keep
serving ordinary requests. Every request is settled at its real cost.
