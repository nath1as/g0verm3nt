# Can conversation change Qwen's predictions?

A local Qwen3 8B Q4_K run changed a generated definition with no meaning
in the test prompt. Disabling the adapter restored the original greedy
completion. The learned update also leaked to unrelated terms when
deliberately forced outside its scope. Term identity still matters.

## What the experiment separates

[The earlier inquiry study](synthesis.md) separates empirical
anticipation from the grounds for using a response. Here the reusable
question is “What does this term mean in this scope?” Its form and
acceptance criterion can be specified before any reading. Learning a
particular usage, fitting parameters and checking a fresh prediction
are empirical steps.

The model can ask for a missing term, examine testimony, read, consult a
meaning, reflect or answer. A separate local inference checks a statement
or new reading for an explicit definition. This lets learning accompany
an answer. The host checks a contiguous quotation, or a name in a
previous question paired with a quotation from the next reply.
A quotation can be authentic while its interpretation is mistaken.
No generated prediction can train its own replacement. The journal
retains rival uses and their sources. A unique active meaning under
ASCII case folding permits a prediction. A direct definition request
can return the checked prediction itself. A more complex question can
consult up to two meanings before responding. No natural-language
answer is a verified rule in the Boolean learner.

## Intervention

The Rust host asks llama-server for unnormalized final hidden vectors at
each position while supplying the desired continuation. The target is
a leading space, the meaning and a newline, up to 64 tokens. It removes
directions spanned by control states, then solves a small ridge system
for an output matrix update B A. Rows of A are normalized residual
states. B has entries only for the target token IDs. At each training
position the requested increase for its target is 24 logits. Other
edited tokens should receive zero increase there. A fit missing this
objective by over two percent of the requested increase is rejected.

The learned factors become a GGUF LoRA adapter on Qwen's output matrix.
A separate inference process decodes with the edit. The original model
file stays intact. Only exact replay permits caching the sparse factors.
The journal remains authoritative on scope and retraction. Cache hits
still require a fresh exact decode. If fitting fails the record remains
testimony. Switching processes adds latency but prevents an active
adapter from affecting the planner. An early shared-process trial
produced repetitive dialogue after an update.

## Local diagnostic

The test taught “nelvane” as “a violet compass carried between towers”.
The fixed probe was 'In this vocabulary, the meaning of "nelvane" is:'.
The control inferred an outsider to a family or tribe. The edited model
gave the target exactly. Switching the weight scale back to zero
restored the control string exactly. The alternative wording 'The word
"nelvane" means:' also yielded the target.

The alternate wording alone would be misleading. We deliberately
bypassed the host scope check and kept the adapter active for other
words. These are exploratory development probes on one invented
definition. They are unsuitable for estimating generalization.

| Intervention | Observed failure |
|---|---|
| Initial unrestricted fit | The probe for sextant gave the learned definition verbatim. |
| Protect only the initial states of eight other terms | Five of six unrelated probes gave the learned definition verbatim. Midnight changed the article. |
| Protect up to three continuation steps as well | One of the same six gave it verbatim. Fragments still appeared elsewhere. |
| Also reduce the logit increase from 48 to 24 | Two of twelve gave it verbatim, velcar and balven. Several others still contained fragments. |

The controls used during fitting are river, garden, nuphal, silver moon,
bridge, question, compass and sorani, excluding the term being learned.
The final diagnostic probes sextant, sailboat, canopy, velcar, midnight,
telescope, harbor, glass, orrery, balven, nirava and umbrella.
The host restricts each adapter to its own term and checks its response.
There is no evidence here of general concept invention, correct
interpretation of arbitrary prose, or improvement to general reasoning.

## Reproduction

From this crate, the first test uses scripted decisions. The second
requires the local Qwen3 model, llama-server and curl. It checks the
intervention and restoration, and prints the out-of-scope responses for
inspection. Other weights and backends may produce different results.

```sh
nice -n 19 ionice -c 3 cargo test --release --locked --offline -j1 --bin talk
nice -n 19 ionice -c 3 cargo test --release --locked --offline -j1 --bin talk real_weight_change -- --ignored --nocapture
```
