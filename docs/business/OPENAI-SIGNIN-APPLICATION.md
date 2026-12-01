# Application dossier: "Sign in with ChatGPT" for the hosted service

*Drafted 2026-12-01. This is preparation for OpenAI's interest form, not the form itself. I have not seen the form's fields. Facts about the programme below come from one web search on 2026-12-01; the two official pages are listed under Sources and should be read before you submit.*

## 1. What the programme is

- "Sign in with ChatGPT" gives an app two separate grants: **identity** (a verified login) and, optionally, **plan usage**, which bills the app's AI requests to the user's own ChatGPT plan.
- **Open-source and locally run personal tools** need no approval. They register a client dynamically on first sign-in.
- **Paid or hosted apps have no self-serve route.** They apply through an interest form, and one developer guide describes this as a limited trial for selected commercial partners. Approvals so far reportedly favour well-known companies.
- Users see one shared pool: a connected app spends their existing plan limits, and they can cap each app at a share of their weekly usage.
- OpenAI's help page lists Go, Plus, Pro and Business as eligible plans. Some third-party write-ups say Plus and Pro only; the help page is the official source.
- Preview gaps reported: image generation, file search, Code Interpreter, native computer use and hosted connectors are not available through plan usage.

## 2. What this means for us

| Use | Route | Approval |
|---|---|---|
| Your own testing with golem and a local daemon | Local personal project, dynamic registration | None reported as needed |
| The hosted service | Interest form | Required, not guaranteed |

Two points about our design that the application has to be honest about:

1. **Our server makes the model calls.** In the hosted design the daemon runs on our infrastructure and calls the provider. So the user's ChatGPT token would be held and used server-side, not on the user's machine. OpenAI may require a particular token-handling arrangement for that. Ask this directly (question 1 in section 5).
2. **Golem is not open source** and the service is paid, so the open-by-default route does not cover the hosted product. Do not register the hosted service as a local or open-source app.

Until approval arrives, the hosted service offers API keys only, as decided in `docs/GOLEM-HOSTED-PLAN.md` (D3).

## 3. What to prepare before applying

- [ ] A registered legal entity and a public website for the brand (xenosynthesis).
- [ ] A one-page product description (draft in section 4).
- [ ] A working demo: golem against a hosted daemon using an OpenAI API key, so OpenAI can see the product exists.
- [ ] Published terms of service and privacy policy (`docs/business/PRIVACY-POLICY-DRAFT.md` is the starting draft).
- [ ] A short security description: how tokens are stored, who can access them, how a user revokes access.
- [ ] Expected usage: number of users in the first months and typical requests per user per day. Use measured numbers from your own testing.
- [ ] A named technical contact and a security contact.

## 4. Draft text for the form

Edit the bracketed parts. Keep claims to what is built on the day you submit.

**Product name:** [xenosynthesis / product name]

**One-line description:** A hosted coding agent with a persistent memory that works on the user's own machine through a terminal client.

**What it does:**
> [Product] is an AI coding agent. Unlike session-based tools, it keeps one long-lived, structured memory per user, so context carries across days and projects without re-reading everything. The reasoning and memory run on our servers. A small terminal client on the user's machine runs commands and edits files, and only after the user approves them locally.

**How we would use Sign in with ChatGPT:**
> Users would sign in with ChatGPT so that the agent's model requests are billed to their own ChatGPT plan. We request identity and plan usage. We call the Responses API only for the signed-in user's own agent turns. We do not pool, resell or share one user's access with another user.

**Why users benefit:**
> Our system is built to use fewer tokens per task: it keeps provider prompt caches warm, trims noisy tool output deterministically, and sends only the context a step needs. A user's plan allowance goes further than with a session-based harness. [Add measured numbers from `tools/live_ab_eval.py` once you have them on an OpenAI model. Do not state a figure you have not measured.]

**How tokens are handled:**
> Tokens are encrypted at rest per user, decrypted only in the memory of that user's own isolated process, never written to logs or to the agent's memory store, and deleted when the user disconnects the provider or closes the account. [True only once chunks P1 and P4 of the plan are built. Do not submit this paragraph before then.]

**User controls:**
> The user can disconnect ChatGPT at any time in the client (`/logout`), sees their usage per model (`/cost`), and approves every command that runs on their machine.

## 5. Questions to ask OpenAI

1. Is server-side use of a user's plan-usage token permitted for a hosted agent, or must requests originate from the user's device?
2. Are background runs allowed (a scheduled task that runs while the user is not connected), or only requests during an interactive session?
3. Which models and features are available under plan usage for approved apps?
4. Are there rate limits or volume caps per app in addition to the user's own cap?
5. What review is required before going from trial to general availability?
6. Is there a required disclosure or consent screen we must show users?

## 6. Things not to do

- Do not use the Codex CLI's own client ID or any private backend endpoint for the hosted service. That older workaround is reported as a terms breach with a risk of account suspension.
- Do not advertise "use your ChatGPT plan" for the hosted service before approval.

## Sources

- [OpenAI cookbook: Integrating Sign in with ChatGPT in your open-source app](https://developers.openai.com/cookbook/articles/sign-in-with-chatgpt) (official)
- [OpenAI help: Sign in with ChatGPT](https://learn.chatgpt.com/docs/sign-in-with-chatgpt) (official)
- [The New Stack: Sign in with ChatGPT](https://thenewstack.io/sign-in-with-chatgpt/)
- [Developers Digest: run coding agents on your plan](https://www.developersdigest.tech/blog/sign-in-with-chatgpt-coding-agents-plan-usage-2026)
- [DEV Community: the OAuth flow and plan usage](https://dev.to/hassann/sign-in-with-chatgpt-for-developers-the-oauth-flow-plan-usage-and-what-it-means-for-your-api-bill-48f7)
- [eesel: how it works, partner apps and limits](https://www.eesel.ai/blog/sign-in-with-chatgpt)
