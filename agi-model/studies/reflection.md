# A question about the learner's own reasoning

The world model predicts an answer. A second instance of the same
Aessence learner asks whether this way of reaching an answer often
fails. It learns across episodes from checked forecasts and can direct
the next check. Its judgments have their own sufficient reasons.

The [protocol](reflection-protocol.md) was fixed at `c87f800` before
scoring. The [full replay](reflection.txt) includes prefix splits, empty
menus, paired outcomes and the unrestricted control.

## The concept it learned

Of 12,972 training checks, 2,048 found mistakes. The 1,680 starting
histories used 10,080 prefix rows, counted once per history. Training
reused those histories for separate checks. Many labels recur across
permutations and prefixes. These are counts of operations on simulated
data, not independent samples or an estimate of live cost.

Of 64 possible six-bit signatures, 43 had at least four checks. The
learner classified a signature as risky when at least one quarter of
its checks failed. It found a rule using two signals.

> Review a definite prediction if a one-field explanation still fits
> the history and allowing a second field reopens the answer.

The starting ceiling was one. In this experiment a ceiling of one means
that a rule using at most one input field fits. The nearest wider ceiling
that admits an opposite answer measures how fragile the inference is.

After scoring, the test exported the learned concept and checked this
interpretation on all 64 signatures. It also checked the complete sets
of smallest reasons. For example, signature 0 is high risk. The two
bits in mask 17 must both be clear to force that judgment. Signature 17
is low risk. Either bit alone suffices. These explanations describe the
current classifier. They do not establish which individual forecasts
will fail.

## Transfer from four to five fields

On the structured split, the 112 five-field tables each appeared with
eight permutations and three prefix lengths. All 2,688 menus contained
a definite unobserved forecast. Together they contained 39,556 such
forecasts, including 3,568 errors before checking.

| Risk before checking | Forecasts | Wrong |
|---|---:|---:|
| High, labeled signature | 9,430 | 3,568 |
| Low, labeled signature | 25,666 | 0 |
| Low, inferred signature | 4,460 | 0 |

The rule placed every error in the high group. Only 37.8% of that group
was wrong. The low group has a simple explanation within this family.
By construction, the true rule uses at most two fields. A low-risk
forecast either already required two fields or survived allowing two.
In both cases every fitting rule at that ceiling agrees, including the
true one. This argument depends on the supplied bound. The training
procedure received six candidate signals, a threshold and a choice of
rule family. It did not discover those primitives.

## What one check bought

Every policy checked one input per nonempty menu. The hit column counts
mistakes caught directly. The last three columns score the whole original
menu after learning from the reply, including the checked prediction.

| Selection | Hits | Correct | Wrong | Open |
|---|---:|---:|---:|---:|
| First | 278 | 36,078 | 1,776 | 1,702 |
| Inquiry | 520 | 34,428 | 526 | 4,602 |
| Smoothed error rate | 434 | 35,022 | 976 | 3,558 |
| Reflection | 336 | 36,208 | 1,478 | 1,870 |
| Reverse risk | 28 | 35,984 | 3,386 | 186 |

Reflection retained the most correct predictions overall. Inquiry found
more mistakes and left fewer wrong answers. Reflection beat inquiry on
final correct count in 362 menus, tied in 2,278 and lost in 48. On direct
hits it won 48, tied 2,408 and lost 232. Checking a mistaken assumption
can reopen many other answers, including some that happened to be right.
At prefix five, even reverse risk retained more correct answers than
reflection while leaving twice as many wrong. Costs of error and
abstention matter.

## Where the rule breaks

On the unrestricted control, 270 menus were empty. Across the remaining
2,418, low-risk forecasts failed 12,356 times in 24,177 predictions
and high-risk forecasts failed 2,099 times in 4,144. Reflection found
1,221 errors and first choice found 1,216. The learned distinction lost
its predictive value. The host still needs to decide which experiences
can be pooled. Whether the learner can detect that change itself is open.

## Reproduce

```sh
nice -n 19 ionice -c 3 cargo run --locked --offline -j1 --example reflection | diff -u studies/reflection.txt -
nice -n 19 ionice -c 3 cargo test --locked --offline -j1 --all-targets -- --test-threads=1
```
