# Legal brief: provider terms, key custody and hosted data

*Drafted 2026-12-01 by Claude. **This is not legal advice.** It is a summary of what was found and a list of questions to take to a lawyer. The findings on provider terms come from web searches on 2026-12-01 and are mostly secondary coverage, not the terms themselves. Read the primary documents listed in section 6 before relying on any of it.*

## 1. Summary

| Area | Position | Risk if we follow the plan |
|---|---|---|
| Using customers' API keys for Claude, OpenAI, Gemini | The route each vendor points third-party products to | Low. Check each vendor's API terms for hosted, multi-user use. |
| Using customers' ChatGPT subscriptions | Allowed only through OpenAI's official sign-in programme; hosted apps must be approved | Low once approved. Not offered before that. |
| Using customers' Claude or Google subscriptions | Prohibited by both vendors and blocked technically | None, because we do not offer it. |
| Holding customers' API keys and tokens | We become custodian of third-party credentials | Medium. Needs security measures and clear terms. |
| Storing customers' code and tool output | We process customer data, possibly personal data | Medium. Needs a privacy policy, a data-processing agreement for businesses, and deletion and export. |
| Running commands on customers' machines | A compromised server could try to act on user devices | Medium. Reduced by local approval in the client; terms should allocate responsibility. |

## 2. Provider terms: what was found

### Anthropic (Claude)
- A written rule from February 2026 says Free, Pro and Max subscription logins cannot power outside tools, including Anthropic's own Agent SDK when used by a third-party product. Third-party clients lost access technically in January 2026.
- A credit scheme for third-party and programmatic use was announced for June 2026 and paused on its launch day. Status after about August 2026 was not confirmed by the search.
- API keys are the stated route for businesses building on Claude.

### OpenAI (ChatGPT)
- "Sign in with ChatGPT" launched in September 2026 and lets users spend their plan allowance in third-party apps.
- Open-source and local personal projects need no approval. Paid or hosted apps apply through an interest form.
- Borrowing the Codex CLI's login for another product is reported as a terms breach.
- Details and the application are in `OPENAI-SIGNIN-APPLICATION.md`.

### Google (Gemini, Antigravity)
- The Antigravity additional terms prohibit third-party use of its login and name an example. The Gemini CLI terms have parallel wording. There was an enforcement wave with account suspensions in early 2026.
- Wrapping headless `agy -p` inside another agent is reportedly outside consumer plans. This is why the `agy` provider is being removed from this project.
- API keys from AI Studio or Vertex AI are the stated route.

## 3. Why a customer waiver does not make unofficial subscription use safe

This was considered and dropped. Recorded here so the reasoning is not lost:

- A waiver binds the customer and us. The vendor is not a party to it.
- We would be a business knowingly building on a breach of the vendor's terms, which exposes us, not only the customer.
- Vendors block third-party clients technically. Working around that means impersonating their client, which raises further legal questions beyond a contract breach.

## 4. Questions for a lawyer

### Provider terms
1. Do the Anthropic, OpenAI and Google **API** terms permit a hosted service where each customer supplies their own key and we make calls on their behalf? Is any of them worded so that the key holder must be the party making the calls?
2. Do those terms restrict storing model outputs, or reusing an output produced with one customer's key for another customer? This decides whether the planned shared-results cache (plan D7, tier 2) is possible even with opt-in.
3. Under OpenAI's sign-in programme, what do we owe OpenAI as an approved app (audit, security standards, usage limits)?

### Credential custody
4. What is our liability if stored keys are stolen and a customer is billed by their provider? Can terms of service cap it, and in which jurisdictions do such caps hold?
5. What security standard is "reasonable" for holding third-party API credentials? Is there a notification duty to customers or providers after a breach?

### Customer data
6. Customer file contents and command output are stored on our servers and sent to the customer's chosen model provider. For business customers, are we a processor and they the controller? What must the data-processing agreement contain?
7. Which data-protection laws apply given where the company is established and where customers are? If any customers are in the EU, what does GDPR require for transfers to model providers outside the EU?
8. The memory store is append-only by design. What is required to honour a deletion request, and is deleting a whole tenant's store sufficient, or must individual items be removable?
9. Customers' code may contain other people's personal data or secrets. What must our terms say about what customers may put through the service?

### Product and liability
10. The client runs commands on the customer's machine after local approval. How should the terms allocate responsibility for damage caused by an approved command?
11. The agent's output is code. What disclaimers and licence terms are standard for generated code?
12. Is anything in the service export-controlled or restricted for certain countries, given it relays to US model providers?

### Company
13. Trade-mark search and registration for "xenosynthesis" and the product names.
14. Which entity form and jurisdiction suits a service of this kind.

## 5. What the plan already does to reduce risk

- Only official routes to each provider (decision D3).
- Keys are encrypted per tenant, decrypted only in memory, and never written to the memory store, events or logs (chunks P1, P4), with an automated test that searches for the secret on disk.
- One isolated process per tenant (D6); no customer code runs on our servers (D1).
- Private data is not deduplicated across tenants at launch (D7).
- Every command on a customer's machine needs approval in the client, which the server cannot bypass (chunk E2).
- Server-side web and tool calls block internal network addresses (chunk T4).

## 6. Primary documents to read

- Anthropic: Consumer Terms, Commercial Terms, Usage Policy, and the Claude Code legal and compliance page.
- OpenAI: Services Agreement, API terms, and the Sign in with ChatGPT developer and help pages.
- Google: Gemini API Additional Terms, Antigravity Additional Terms (clause 6), Gemini CLI terms.

## Sources for section 2

- [The Register: Anthropic clarifies ban on third-party tool access](https://www.theregister.com/software/2026/02/20/anthropic-clarifies-ban-on-third-party-tool-access-to-claude/5014546)
- [The Register: Anthropic tosses agents into the API billing pool](https://www.theregister.com/ai-ml/2026/05/14/anthropic-tosses-agents-into-the-api-billing-pool/5240748)
- [Groundy: Anthropic bans third-party subscription auth](https://groundy.com/articles/anthropic-bans-third-party-use-subscription-auth-three-stage-repricing/)
- [OpenAI cookbook: Sign in with ChatGPT](https://developers.openai.com/cookbook/articles/sign-in-with-chatgpt)
- [OpenAI help: Sign in with ChatGPT](https://learn.chatgpt.com/docs/sign-in-with-chatgpt)
- [swift-claw research note on ChatGPT subscription auth](https://github.com/ivan-magda/swift-claw/blob/main/docs/research/chatgpt-subscription-auth-provider-abstraction-2026-07-05.md)
- [Gemini CLI discussion #20632: Antigravity bans and reinstatement](https://github.com/google-gemini/gemini-cli/discussions/20632)
- [i10x: what the Antigravity terms ban](https://i10x.ai/news/google-account-bans-antigravity-third-party-agents-what-terms-allow)
