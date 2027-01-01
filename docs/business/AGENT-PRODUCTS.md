# Agent products for Xenosynthesis

Start with a decision that a team already checks repeatedly. Give them a
reason to keep Xenosynthesis in the loop even when they change assistants.
The first candidate is release readiness across CI, review and rollout gates.

[Hermes](https://hermesagent.com/docs) already offers agents, persistent
memory, skills, scheduled tasks and many chat integrations. Its
[script-only scheduler](https://hermesagent.com/docs/guides/cron-script-only)
can already run a basic monitor without an LLM. A fair comparison has to
include a cheap hand-written check. Its [MCP support](https://hermesagent.com/docs/user-guide/features/mcp)
also gives us a path into interactive agent workflows.

## What we can sell together

The order below is a hypothesis about reuse and customer value. Only
the first row is a new working pilot. The others describe potential offers
and their technical starting points.

| Offer | Initial buyer and job | What exists | Commercial test |
|---|---|---|---|
| [Watch](../../golem/crates/xeno-watch/README.md) | Release lead tracking whether deployment is blocked | Rust check, decision receipts, local replay, change alerts on stdout | Charge per monitored project. Measure false, missed and late alerts alongside cost per meaningful change. |
| Decision tools for agents | Teams using Hermes, Golem or another tool client to triage queues | [Decision API](../../crates/agd-gateway/DECISIONS.md), scoped observations and exact Boolean grounds | Package preview and explicitly authorized execution as separate MCP tools. Compare time and cost per correct resolution. |
| CI repair | Maintainers who want a proposed fix when Watch finds a failure | [Repair jobs](../../crates/agd-gateway/src/jobs.rs), [webhooks](../../crates/agd-gateway/src/webhook.rs) | Offer verified patches per repository. Require a reproducible failing test, passing regression checks and human review. |
| Reusable procedures | Engineering teams repeating the same investigation | [Verified lessons](../../crates/agd-runtime/src/lessons.rs) and [skill design](../specs/SKILLS-AND-AGENTS.md) | Sell a team library with dependencies, replay tests and withdrawal on drift. Measure fixes reused and stale proposals prevented. |
| Hosted Golem | Teams needing long-running private workflows | [Intentions](../../crates/agd-runtime/src/scheduler.rs), [delegation](../../crates/agd-runtime/src/orchestration_tools.rs), [hosted architecture](../GOLEM-HOSTED-PLAN.md) | Test a seat plus compute allowance only after permission, recovery and tenant isolation trials. |

Use one release workflow to test the first three offers. A watch can
explain a blocker. An agent can request the missing evidence. If the
blocker is a test failure the operator can choose a repair job. Permission
to observe must never authorize a repair, message, merge or deployment.
Keep durable account memory a separate opt-in from transient API processing.

## First pilot and reasons to stop

1. Replay chronological snapshots from one project with the owner's
   permission. Include unchanged runs, irrelevant changes, a withdrawn
   approval, a changed rule, a stale source and outages. Keep a human
   adjudication for each expected transition. A source connector must
   detect a stale feed before trusting a snapshot.
2. Compare the same sequence against a direct Boolean script, a script
   with exact input caching, an ordinary agent and Watch. On pure Boolean
   rules a direct script can win outright. Look for an advantage when
   different goals share text classifications or rules change frequently.
3. Count all checks, checks avoided locally, classifier calls, cached input,
   uncached input, output including reasoning, retries, human interventions,
   latency and maintenance time. Use actual provider invoices where available.
   Flag incomplete usage. Include host and delivery costs and missed alerts.
4. Stop a rollout on an incorrect local replay or a silent withdrawal.
   If there is no measurable advantage over an ordinary script after
   onboarding and maintenance, keep Watch as an integration example.
   Test willingness to pay before building another messaging client.

## What the pilot establishes

In the loopback test a failed CI check settles the release question.
Sixteen review revisions then produce no gateway calls. Restoring CI
withdraws the old answer and exposes the missing review. The example
uses synthetic data and a real gateway binary. It does not measure hosted
delivery, customer demand, or savings over an optimized hand-written rule.
