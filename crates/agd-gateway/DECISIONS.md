# Asking only for missing observations

`POST /v1/decisions` evaluates one or more Boolean goals on named inputs.
Supply a Boolean when the application knows a fact. Supply a record and
a criterion when a classifier might need to read it. Ordinary chat is unchanged.
The sibling Aessence checkout needs commit `4ed7036` or later.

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
- `usage` is null for local requests. Provider calls use the gateway's
  reported token counts, where missing counts default to zero. Usage
  from parseable successful responses is metered even on rejected answers.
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

The in-memory history expires on access after five minutes and resets
before a request could exceed 256 entries. At most eight scopes per tenant
and 64 overall are held. Idle scopes can be evicted. Concurrent calls in
one scope serialize around lookup and settlement. Tenant deletion purges
the tenant's scopes.

## Bounds and replay

Use up to six inputs and one to sixteen goals. Input names start with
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
output tokens. The other 34 requests required no provider call.

The original study accepted 66 decisions under strict whole-batch
classification. Replaying saved message contents inside reconstructed
assistant envelopes settles 69 correctly, leaves two open and rejects
one truncated response. The extra three follow from known parts of
abstaining replies. This offline result assumes otherwise acceptable
envelopes and leaves the original live score unchanged.
