# Asking only for missing observations

`POST /v1/decisions` evaluates one or more Boolean goals on named inputs.
Supply a Boolean when the application knows a fact. Supply a record and
a criterion when a classifier might need to read it. For ordinary chat see [extracting questions from chat](#extracting-questions-from-chat).
The sibling Aessence checkout needs commit `eb1eead` or later.

## Preview a decision

Use the usual gateway authentication. Set `model` to the exact default
model configured for the OpenAI chat endpoint. This example uses the
loopback test provider.

```json
{
  "scope": "internal",
  "subject": "case-7",
  "model": "fixture",
  "inputs": {
    "pending": true,
    "email": {
      "source": "inbox", "revision": "1",
      "criterion": "Buyer requested review", "text": "requested"
    },
    "parcel": {
      "source": "carrier", "revision": "1",
      "criterion": "Delivery delayed", "text": "on time"
    }
  },
  "goals": {
    "review": "pending ? (email ? Bool(true) : parcel) : Bool(false)"
  }
}
```

With a cold session this returns HTTP 200 and the following receipt.
The slot order is lexical. Bit zero represents the first slot.

```json
{
  "slots": ["email", "parcel", "pending"],
  "required": {
    "email": {"goal": "review", "worlds": [4, 5]},
    "parcel": {"goal": "review", "worlds": [4, 6]}
  },
  "sent": [], "reused": [], "abstained": [],
  "evidence": {"pending": true},
  "goals": {"review": null},
  "usage": null
}
```

Worlds 4 and 5 both have a pending case and an on-time delivery.
Only the email differs, and that changes the decision. Every required
slot has such a witness. Flipping any omitted unknown bit leaves all
goals unchanged throughout the compatible assignments. These flips
connect every two completions that agree on the required bits. This
proves minimality for **one simultaneous batch** under independent
Boolean possibilities. An adaptive strategy can sometimes ask fewer
questions by waiting for the first answer.

## Allow a batch

Resubmit the request with `"allow_provider": ["email", "parcel"]`.
If the list omits a required name, the entire request stays local and
returns the current preview. This also covers a cache miss after preview.
Only required criterion and text pairs enter the classifier message,
in slot order. The gateway supplies a fixed system prompt and its own
configured model, privacy preferences and output limit. The usual
authentication, tenant checks, rate limits and spend gate apply.

On `[true, false]`, the review is settled with
`{"value":true,"grounds":[["email","pending"]]}`. Each grounds array
names an inclusion-minimal subset of the reported evidence sufficient
for that result. A constant has an empty ground. A goal with conflicting
possible answers stays `null`. Setting `pending` to false settles this
goal locally, even with no previous observations.

- `required` describes the plan before the call. `sent` lists actual
  question names. `reused` lists observations recovered from the session.
- A provider `null` marks an abstention. Other answers may settle goals
  in this response. Only complete batches enter history.
- `usage` is null for local requests. For provider calls, `totals_reported`
  indicates that every round supplied prompt and completion counts.
  `cache_reported` indicates valid cache counts across all rounds.
  Existing counters still default missing counts to zero. Check the flags
  before using them to estimate costs. `reasoning_tokens` is null unless
  every round reports a valid count. Reasoning is included in completion
  tokens. Usage from parseable successful responses is metered even on
  rejected answers.
- A mismatched model, wrong answer count, refusal, truncated reply or
  invalid answer yields 502. An unavailable provider or history yields
  503. Invalid policies or inputs yield 400. Bodies over 64 KiB yield 413.

## Reusing an observation

Opt in with both `X-Agd-Zk-Cache: true` and `X-Agd-Session-Key` containing
a private random secret of at least 16 bytes. Use the same headers for
preview and execution. The aeXistence history holds keyed membership
digests. It binds the tenant, secret, scope, subject, endpoint, model,
classifier prompt, slot name, source, revision, criterion, exact record
and answer. Client Boolean inputs are always read afresh. A different
goal can use a prior observation, and changing one source leaves the
other sources available.

Use `scope` to identify a shared authority and interpretation. Rotate it
when those assumptions or a model behind a mutable alias change. Supply
only independent, self-contained records suitable for processing together.
A model can misclassify, follow injected instructions or respond
differently in another batch. Aessence proves the consequences conditional
on the observations. It cannot certify their truth.

Each in-memory history expires on access after five minutes and holds up
to 256 observations. Previews and cache hits can read a full history.
Only a successful write that would overflow it removes the oldest 32
observations outside the current request. The gateway retains reused
observations and resets aggregate ordering hints on rotation. Rotation
keeps the original expiry. At most eight scopes per tenant and 64 overall
are held. New writable scopes can evict idle scopes. Preview misses leave
other scopes alone. Concurrent calls in one scope serialize around lookup
and settlement. Tenant deletion purges the tenant's scopes.

## Bounds and replay

The explicit decisions endpoint accepts up to six inputs and one to
sixteen goals. Input names start with
an ASCII letter and contain up to 64 ASCII letters, digits or underscores.
Use declared names, `Bool(true)`, `Bool(false)`, parentheses and `? :`
in expressions of at most 512 bytes. Scope, subject, model, goal name,
source, revision and criterion are nonempty and at most 256 bytes each.
A record must have nonblank text.

Run from the repository root with no provider credentials.

```sh
nice -n 19 ionice -c 3 cargo test -j1 --locked --offline -p agd-gateway --lib decision -- --nocapture
nice -n 19 ionice -c 3 cargo test -j1 --locked --offline -p agd-aex --lib observations
```

The HTTP replay changes a parcel, closes a case, reopens it after an
email change, then asks an inverted question. It includes an unrelated
survey. The eager control asks for all three records as additional goals.
All four strategies returned the same five answers with the scripted
classifier.

| Strategy | Provider calls | Records sent | JSON body bytes |
|---|---:|---:|---:|
| All records | 5 | 15 | 2,513 |
| Aessence policy only | 4 | 7 | 1,828 |
| All records with aeXistence reuse | 3 | 5 | 1,364 |
| Aessence policy with aeXistence reuse | 2 | 4 | 937 |

These are measured upstream HTTP request bodies on one synthetic trace.
No live token prices, real model accuracy or conversational savings follow
from the replay.

## Replaying the Flash archive

For `hf:deepseek-ai/DeepSeek-V4.1-Flash-1214` the gateway accepts the
provider echo without the initial `hf:`. The full configured name remains
part of the history key. This exact model uses low reasoning effort and
up to 512 output tokens to accommodate reasoning. Other models use up
to 128. The configured output cap applies to both.

The optional study 265 replay needs the sibling checkout containing
`scripts/residual/cases.jsonl` and `plans/265-results/flash.jsonl`.

```sh
AESSENCE_ARCHIVE="$(realpath ../aessence)" nice -n 19 ionice -c 3 cargo test -j1 --locked --offline -p agd-gateway --lib decision_flash_archive -- --ignored --nocapture
```

All 72 requests run through the HTTP gateway. For each of 38 calls
the test checks the privacy preferences separately, removes them,
then checks the length and digest of the remaining request against
the saved Flash request. The meter reproduces 4,995 input and 5,651
output tokens. The archive reports 5,344 reasoning tokens within those
outputs. The successful HTTP receipts expose 4,832, with the remaining
512 belonging to the truncated reply. The other 34 requests required no
provider call. This is a replay of recorded usage, not a current price quote.

The original study accepted 66 decisions under strict whole-batch
classification. Replaying saved message contents inside reconstructed
assistant envelopes settles 69 correctly, leaves two open and rejects
one truncated response. The extra three follow from known parts of
abstaining replies. This offline result assumes otherwise acceptable
envelopes and leaves the original live score unchanged.

## Extracting questions from chat

Use `POST /v1/chat/completions` with the usual authentication. Add
`X-Agd-Concepts: preview` to see the inferred question and the Aessence
plan without contacting the provider. Replace `fixture` with your
gateway's default chat model.

```json
{
  "model": "fixture",
  "messages": [
    {
      "role": "user",
      "content": "Are any of these tickets urgent?\n- Production checkout is down.\n- Please send my receipt."
    }
  ]
}
```

The preview assigns `a` and `b` in first-occurrence order. It asks
`Is this ticket urgent?` for each record and compiles `a?Bool(true):b`.
It includes the original list positions, the exact expression, evidence,
minimal grounds and a pair of possible assignments for each missing
observation. Changing *any* to *all* changes the expression to
`a?b:Bool(false)`. The observations remain useful.

| X-Agd-Concepts | Recognized request | Unsupported chat |
|---|---|---|
| Omitted | Existing chat behavior | Existing chat behavior |
| `preview` | Local decision receipt | HTTP 400 |
| `only` | Execute the extracted decision | HTTP 400 |
| `auto` | Execute the extracted decision | Existing chat behavior, potentially forwarding the full prompt |

Both execution modes authorize **any listed record** needed at execution
time. A preview reserves no observations. For individual disclosure
limits use `/v1/decisions` with an explicit allowlist. Once extraction
succeeds, a provider error ends the request without a fallback chat call.

Execution returns a chat completion containing `Yes`, `No` or `Unknown`.
The last means both outcomes remain possible. Usage reflects provider
work. The response headers `X-Agd-Concepts-Sent` and
`X-Agd-Concepts-Reused` count distinct observations. Local answers have
zero provider tokens. For provider-backed completions, check
`usage.totals_reported` and `usage.cache_reported` as above. When complete,
reasoning counts appear in `usage.completion_tokens_details.reasoning_tokens`.

For periodic checks, [xeno-watch](../../golem/crates/xeno-watch/README.md)
consumes explicit decision receipts and reports changes with one sufficient
ground for each answer.

To reuse classifications across requests, also set `X-Agd-Zk-Cache: true`
and a private random `X-Agd-Session-Key` as above. Use a separate session
per authority and interpretation. The cache isolates chat from explicit
decisions. Identity follows the exact record and singular question
through reordering, duplication, edits to other records and changes of
threshold. Duplicate rows vote separately and share one classification.
Changing the record, noun or predicate requires fresh evidence.

### Supported English questions

Send one plain user message, optionally with `temperature: 0`,
`stream: false` and `n: 1`. The first line holds one question. Put one
to 32 records on subsequent lines with `- ` or `* ` bullets. A single
record may omit its bullet. The following are examples.

```text
Are at least 2 of these reviews positive?
- I really like it.
- It arrived broken.
- I really like it.

Does this email request a refund?
Please credit my card for the damaged item.

Do all of these reports contain the exact text "E42"?
- checkout E42
- billing E42
```

- Use `Is this`, `Does this`, `Are any of these`, `Do all of these`,
  `Is each of these`, or `Are at least N of these` and corresponding
  verb forms. N is a nonnegative integer.
- Use review, ticket, email, message, comment, record, document, report,
  item, order, invoice, request, post or note, with a final s for lists.
- Use urgent, positive, negative, neutral, overdue, spam, critical,
  resolved, unresolved, approved, rejected, paid, unpaid, refundable,
  actionable, late or damaged. A verb question can use mention, report,
  request, recommend or describe with a simple object.
- `contain the exact text "…"` performs case-sensitive substring matching
  locally. The quoted text must be nonempty and contain no escapes.
- Additional chat history, tools, streaming, other body options and
  transformation headers stay outside this extraction path.

Opt in only for independent records. The syntax check cannot prove
that a sentence is self-contained or that a model will classify it
correctly. Relational questions, explanations and conversational memory
belong on the ordinary path.

### Choosing how many records to send at once

The default sends all indispensable questions in **one provider call**
if the answer is open. To allow multiple rounds, set
`X-Agd-Concept-Batch` to an integer from 1 through 32 alongside
`X-Agd-Concepts`. For example, `4` sends up to four distinct records
at a time. When the remaining questions exceed the batch size, the
gateway prioritizes larger multiplicities and breaks ties by first
appearance. It checks the remaining questions again after every round.
This ordering is a heuristic. A small batch can increase latency and cost.
For a learned first batch with at most one follow-up, see
[adaptive batches](#adaptive-batches).

Previews show `threshold.needed`, the vote counts in `threshold.weights`
in slot order, the simultaneous witnesses in `required` and the proposed
`first_batch`. Above six rows, `expression` is null. Aessence computes
reachable vote totals directly. For a settled large list it returns
one minimum-cardinality ground with `ground_mode` set to `one_minimum`.
This avoids enumerating every possible assignment and every tied proof.
For example, if eight identical tickets and seven distinct others need
eight positive votes, only the repeated ticket can change the answer.

Each further round checks tenant status, spend and rate limits. The
`X-Agd-Concepts-Calls` response header counts classifier calls. Usage
sums reported tokens from all rounds. A failed later round leaves prior
work metered. The gateway commits new observations together only when
all rounds succeeded with no abstentions.

An abstaining record stays unknown and is never retried in that request.
Aessence checks the two extremes in which every abstention is false or
every abstention is true. A remaining input can change the report only
if it can flip one of those two outcomes. Neither hypothetical extreme
enters evidence. For example, with vote weights 2, 2, 1 and a threshold
of 3, if both double votes abstain, the last record can be skipped.
Either reply leaves the result unknown.

### Measuring extraction overhead

Run the offline HTTP comparison with a scripted provider.

```sh
nice -n 19 ionice -c 3 cargo test -j1 --locked --offline -p agd-gateway --lib decision_chat_replay -- --nocapture
```

| Seven ticket questions | Calls | First request bytes | Total request bytes |
|---|---:|---:|---:|
| Ordinary chat with exact caching enabled | 7 | 420 | 2,810 |
| Extracted with observation reuse | 3 | 675 | 1,654 |

These figures count upstream JSON bodies. The first call pays for the
classification instructions. Reuse offsets that overhead in this trace.
A single request can cost more. The scripted replies test routing and
recombination. Live model accuracy and billed savings need separate tests.

The 32-ticket replay compares the same cold question under two batch
sizes. It asks whether any ticket is urgent.

| First urgent ticket | One call, bytes | Groups of four, calls | Records sent in groups | Bytes in groups |
|---|---:|---:|---:|---:|
| First | 3,557 | 1 | 4 | 735 |
| Last | 3,556 | 8 | 32 | 6,300 |
| None | 3,614 | 8 | 32 | 6,358 |

Run the comparison with the local scripted classifier.

```sh
nice -n 19 ionice -c 3 cargo test -j1 --locked --offline -p agd-gateway --lib decision_wide -- --nocapture
```

### Learning which record to ask about first

Use this option for repeated independent classifications with a stable
vocabulary. The following headers enable single-record rounds and
learning. Supply the session key privately and use a separate random
key per authority.

```http
X-Agd-Concepts: only
X-Agd-Concept-Batch: 1
X-Agd-Concept-Order: learned
X-Agd-Zk-Cache: true
X-Agd-Session-Key: <private random secret of at least 16 bytes>
```

With `preview`, inspect `first_batch` and `reordered` without making a
call or training. The `X-Agd-Concepts-Reordered` response header reports
whether the learned ranking changed the proposed or sent order for
any round. The default order remains stable. Omitting the order header
disables both learning and the use of learned hints. The exact cache
remains independent. A request using the learned option without a
private cache session returns HTTP 400.

Aessence first identifies the records that can affect the answer.
Larger multiplicities retain priority. Among equal weights, the
gateway favors the polarity requiring fewer additional votes. For
*any*, a likely positive comes first. For *all*, a likely negative
comes first. Equal distances keep the original order. Each answer
still requires the ordinary sufficient grounds. Ordering cannot add
evidence, skip verification or settle a new record by prediction.

The session keeps aggregate counts for keyed word digests, scoped by
the model, prompt, source, revision and exact question. Each distinct
new record contributes up to 24 different lowercase words from its
first 64 alphanumeric tokens, ignoring words over 48 bytes. The score
compares word frequencies among positive and negative readings. It
requires at least two records of each polarity and ignores words seen
only once. The session stores no raw vocabulary. These counts are
sensitive derived data and expire with the observation history.

Only complete successful requests update counts. Cache hits, duplicate
positions, abstaining requests and failed rounds contribute nothing.
When newly observed positives score lower on average than negatives
in the same request, the gateway replaces that question's counts with
the new sample. A one-sided sample cannot detect a reversal. Selective
sampling, noisy labels and changes in vocabulary can make this ordering
worse. Earlier exact observations retain their original scope. Rotate
the session key if their interpretation changes.

### Adaptive batches

For repeated questions with uneven record sizes, use the same private
session headers and replace the numeric batch size with `adaptive`.

```http
X-Agd-Concepts: only
X-Agd-Concept-Order: learned
X-Agd-Concept-Batch: adaptive
X-Agd-Zk-Cache: true
X-Agd-Session-Key: <private random secret of at least 16 bytes>
```

The gateway proposes a first batch from the records still capable of
changing the answer. Positive and negative scores forecast the respective
votes. Zero scores make no forecast. Given the exact evidence, Aessence
finds a minimum-byte subset whose predicted replies would settle the
threshold even if every other vote went against them. A repeated record
contributes its full vote count for one classification. Two short records
can cost less than a long one with two votes. The price includes both
layers of JSON escaping. Ties favor fewer records, then the smaller slot
mask. The optimization covers opening request bytes only.

If even all forecasts together would leave the question open, the gateway
sends the ordinary full batch. After a partial opening, the gateway checks
the actual replies including abstentions. If necessary it requests all
remaining pivotal records together, subject to spend and rate limits.
This caps provider calls at two. A wrong forecast can still cost an extra
round and another copy of the classifier prompt. Preview shows the planned
`first_batch` without treating any forecast as evidence.

#### When to split a batch

The gateway tries a smaller candidate once in a new group. Then it uses
the last eight completed trials for that question in the private session.
Single-record and multi-record candidates have separate histories, as
do positive and negative forecasts. The gateway replays each candidate
against the prior evidence and just the observed labels for its slots.
This works even when it chose to send the full batch. No extra call is
needed. A trial succeeds if the candidate alone settles either answer.
Abstentions, failed requests, previews and exact hits add no trials.
Resetting a question's ordering hints clears its history too.

When a smaller candidate exists, the preview includes an `adaptive`
object. Its `candidate` lists proposed slots. The actual `first_batch`
may still be the full batch. All sizes measure serialized upstream
JSON request bodies, including the configured model and privacy fields.

| Field | Meaning |
|---|---|
| `candidate_bytes` | Bytes for the proposed opening |
| `one_batch_bytes` | Bytes to ask all currently necessary questions together |
| `max_split_bytes` | Bytes for the opening plus a second call covering every remaining record |
| `recent_settled`, `recent_trials` | Sufficient openings and total trials in this group |
| `split` | Whether the proposed opening will be used under this snapshot |

For each historical success, credit the difference between the current
one-batch and candidate sizes. For each miss, charge the difference
between the maximum split size and the one-batch size. Split only if
the credit exceeds the charge. Ties take one call. A follow-up can be
smaller if some records become irrelevant. The estimate assumes a
record would have received the same label in a smaller batch. A real
classifier may change its reply, and recent outcomes may mislead.

#### Replay after one-sided misses

```sh
nice -n 19 ionice -c 3 cargo test -j1 --locked --offline -p agd-gateway --lib decision_adaptive -- --nocapture
```

Each arm starts with the same eight training records. On eight fresh
pairs, the predicted positive record and the other record are both
negative. These replies give no mixed sample to the reversal detector.
On the next 24 pairs the predicted record is positive again. The test
checks the answer on every request and compares the adaptive preview
with actual HTTP bodies, including quotes, backslashes and Unicode.

| Strategy | Provider calls including training | Upstream JSON bytes |
|---|---:|---:|
| Learned order, one record per round | 41 | 18,492 |
| One batch per request | 33 | 16,772 |
| Adaptive batches with replay | 34 | 16,161 |

The first miss costs an extra call. Replaying full batches lets the
gateway resume splitting when the signal returns. These figures measure
a scripted workload. They do not predict token charges or latency.

#### Replay with a reversed signal

```sh
nice -n 19 ionice -c 3 cargo test -j1 --locked --offline -p agd-gateway --lib decision_learned -- --nocapture
```

Each strategy pays for one opening batch of eight labeled tickets, then
receives 16 fresh lists and eight more after the two queue labels swap
meaning. Every ticket ID is new. Each list has a single decisive row,
rotated through all eight positions. The questions alternate between
*any* and *all*. The scripted classifier makes the queue label perfectly
predictive within each phase.

| Strategy | Fresh calls | Calls after reversal | Total calls including opening | Upstream JSON bytes |
|---|---:|---:|---:|---:|
| One record at a time in list order | 72 | 36 | 109 | 48,372 |
| One record at a time in learned order | 16 | 16 | 33 | 14,879 |
| One batch per request | 16 | 8 | 25 | 19,548 |
| Adaptive batches | 16 | 9 | 26 | 12,429 |

On the first reversal, learned ordering took eight calls while list
order took one. Adaptive batching took two calls and 1,183 bytes on
that request, compared with one call and 791 bytes for a full batch.
All 24 follow-up answers matched the fixture in each
strategy. The default single batch still made the fewest calls overall.
The replay measures request traffic. It provides no live pricing,
latency or accuracy estimate.
