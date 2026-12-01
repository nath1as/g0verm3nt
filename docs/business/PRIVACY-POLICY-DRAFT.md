# Privacy and data policy (draft)

*Drafted 2026-12-01 by Claude as a starting point. **Not reviewed by a lawyer and not ready to publish.** It describes the service as planned in `docs/GOLEM-HOSTED-PLAN.md`; several statements only become true when the named chunks are built. Items in [brackets] are decisions or details you still have to supply. Part A is the text for customers. Part B is internal.*

---

## Part A: policy text for customers

### 1. Who we are
[Company name, legal form, address, contact email]. "The service" is the hosted agent and the terminal client, golem.

### 2. How the service works, in short
The agent's reasoning and memory run on our servers. Golem runs on your machine. When the agent wants to read a file or run a command, it asks golem, and golem asks you unless you have already allowed that kind of action. Model requests go from our servers to the AI provider you connected, using your own key or sign-in.

### 3. What we collect

| Data | Examples | Why |
|---|---|---|
| Account data | Email, login identifiers, plan | To run your account |
| Agent memory | Your prompts, the agent's replies, the parts of files the agent read, command output, summaries the agent wrote | This is the product: the agent's long-lived memory |
| Provider credentials | API keys or sign-in tokens for your AI provider | To make model requests for you |
| Usage records | Token counts, model names, timings, cost estimates | To show you usage and to operate the service |
| Technical logs | Connection times, error reports, client version | Security and debugging |

We do not collect files the agent did not read, and golem does not scan your machine.

### 4. Where your data goes
- **Our servers**, in [region/hosting provider].
- **Your AI provider.** The context for each request, which can include your code and command output, is sent to the provider you chose (for example Anthropic or OpenAI) under your account with them. Their terms and privacy policy govern what they do with it.
- **Nobody else.** We do not sell your data or use it for advertising.
- [List any sub-processors: hosting, email, payments, error tracking.]

### 5. What we do not do
- We do not train AI models on your data.
- We do not share your private data with other customers.
- [If the shared-results feature is built:] Results the agent derives from **public** material, such as a summary of an open-source library, may be reused for other customers **only if you opt in**. Nothing derived from your private files is ever shared.

### 6. Your provider credentials
Your keys and tokens are encrypted, used only to make your own requests, never written to the agent's memory or to logs, and deleted when you disconnect the provider or close your account. You can disconnect at any time with `/logout`. If you believe a key is exposed, revoke it with your provider as well.

### 7. How long we keep data
- Agent memory: kept while your account is open, because it is the agent's memory. [Decision: an optional retention limit, for example delete memory older than N months.]
- Technical logs: [30/90] days.
- After you close your account: all your data is deleted within [30] days, including backups within [N] days.

### 8. Your choices
- **Export:** you can request a copy of your agent memory. [Format and how.]
- **Delete:** you can delete your account and all its data. [Decision: whether deleting individual items is offered; the memory store is append-only, so this needs design.]
- **Access and correction:** contact [email].
- If you are in the EU or UK you also have the rights given by GDPR, including complaint to your data-protection authority. [Confirm with a lawyer.]

### 9. Security
Each customer's agent runs as its own isolated process with its own data store. Data is encrypted in transit. [Decision: encryption at rest for the memory store, per customer or per disk.] Commands on your machine run only through golem and only with your approval. No system is perfectly secure; we will tell you without undue delay if a breach affects your data.

### 10. What you should not put through the service
Do not use the service with data you are not allowed to share with us or with your AI provider, such as other people's personal data without a legal basis, or material under a confidentiality duty that forbids it. The agent tries to detect and mask secrets such as passwords in what it reads, but this is not guaranteed.

### 11. Business customers
If you use the service for your organisation, we act on your instructions for the data you put through it. A data-processing agreement is available at [link].

### 12. Changes
We will announce material changes at least [30] days before they take effect.

---

## Part B: internal notes

### Decisions still open
| # | Decision | Notes |
|---|---|---|
| 1 | Hosting region and provider | Affects GDPR transfers and bandwidth cost |
| 2 | Encryption at rest for the memory store | Per-tenant keys rule out private dedup across tenants, which is already deferred (plan D7) |
| 3 | Retention limit | Default "kept while account is open" is the simplest and matches the product |
| 4 | Item-level deletion | Needs an aeXistence capability; whole-tenant deletion is straightforward |
| 5 | Export format | Likely a structured transcript; chunk C10 produces one |
| 6 | Shared-results opt-in | Depends on provider terms, question 2 in `LEGAL-BRIEF.md` |
| 7 | Staff access | Who can read a tenant's store, how it is logged |

### Statements that depend on unbuilt work
| Statement | Depends on |
|---|---|
| Keys encrypted, never in memory store or logs | Chunks P1, P4 |
| Isolated process per customer | Chunks T1, T3 |
| Commands only with local approval | Chunk E2 |
| `/logout`, usage display | Chunks C11, C14 |
| Export | Chunk C10 |
| Secret masking | Exists today (the redactor in `agd-core`) |

Do not publish Part A until every row in this table is true.

### Internal handling rules to adopt
- No staff reading of tenant memory without the customer's request or a logged security reason.
- Provider credentials never appear in support tooling.
- Backups are encrypted and expire on a fixed schedule so that deletion completes.
- A written breach procedure with named contacts.
