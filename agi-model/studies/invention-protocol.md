# Can the agent discover a useful question about its own reasoning history?

Freeze before scoring. Reuse the [trust study](trust-protocol.md)
reflection model, low-risk menus, one first-in-menu check and training
streams (101 through 116). Keep the original utility. Every policy sees
the same audit at the same time. Freeze all fitted rules for testing.

## Candidate questions

The original eight context bits are available on the current inference.
A completed audit provides those eight bits at dispatch and one error bit.
Generate temporal questions by counting a selected bit among the last
2, 4, 8 or 16 completed checks in the current stream. Test every positive
threshold up to the window length. Missing checks add nothing. Bits are
ordered as in the trust study with error last. Order questions by current
bit first, then historical bit, window and threshold, each ascending.
This gives 278 questions before composing them.

Learn whether to withhold from each paid training check. Include constants,
every single question, and every unordered pair under every binary Boolean
function. Require at least eight checks in each input cell for nonconstant
candidates. Maximize training utility (+1 correct release, -2 wrong
release, zero withheld). Break ties by fewer questions, lexicographically
earlier question indices, then smaller numeric truth table with first
question in the low argument bit. No special treatment for disruptions.

Compare fixed release, pooled monitoring, the original learned trust
policy, the same two-question search over the current eight bits only,
current bits plus error history, single questions using the full menu,
and unrestricted pairs on that menu. All methods have the same label
budget. Search work differs. Report selected questions and fitting scores.

## Evaluation

Use the original 288-episode stable, triple and unrestricted conditions
on fresh seeds 401 through 432. Also test triple and unrestricted
conditions with three shorter shifts on seeds 501 through 532. For the
latter use the shifted generator on episodes 32 through 63, 128 through
159 and 224 through 255 (zero-based inclusive), otherwise two fields.
Keep the same draws and prefix cycle. Reset histories between streams.

Record correct, wrong, withheld, utility, checks and empty menus. Compare
the full pair learner with all controls using per-stream wins, ties and
losses. Separate normal and shifted episodes. Count disagreements and
utility changes versus single questions and original trust. Count how
many previously identical eight-bit contexts receive both answers under
the new rule. Confirm agreement with a separate scalar search on small
fixtures. The grammar, primitive signals and score remain host supplied.
