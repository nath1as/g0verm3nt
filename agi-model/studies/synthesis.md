# SynthSapience 0.1 · does a learned question improve the next inquiry?

Yes, in a controlled family whose solutions reuse two learned questions.
The effect almost disappears when the relevant pairing changes. On random
four-field tables the model would earn more by leaving everything open.

The [plan and critique](synthesis-protocol.md) were committed at
`baed1fc` before implementation. The [full replay](synthesis.txt)
reports every budget, policy and control. The [exhaustive check](synthesis_cube.txt)
was added after the sampled run, with the same learner. Its informed
control was added to check how hard this task is with stronger assumptions.

## Where the distinction enters the program

Consider four switches. A learner may anticipate when a light will go
on. It can also ask whether the light's behavior is a function of two
questions it already knows how to answer. These abilities can disagree.

* **Anticipation** is a small trainable classifier. Its inputs are a bias,
  signed responses of active predicates and all pairwise products. It
  starts each fit at zero and updates on errors and ties for at most 64
  passes through the ordered evidence. A zero margin leaves the answer
  open. At twelve readings the live model freezes a candidate for all
  sixteen inputs. This is a limited model of empirical anticipation.
  It does not implement a full theory of intuition or sentience.
* **Signification** is modeled here by making a distinction addressable
  as a typed question. The term is a task ID within a scope. The ground
  includes its receipts. The form relates four Boolean fields to a Boolean
  answer. The criterion requires agreement on every input. An ID alone
  cannot establish this relation. The form of the question can be fixed
  before any execution. Fitting, asking and checking still require work
  and their outcomes are empirical.
* **Composition** uses Aessence's `Laws` over raw fields and previously
  established concepts. The learner searches binary operations, retains
  alternatives, and asks for a setting that divides surviving explanations.
  When the grammar settles or fails, `Model::seek_from` looks for a test
  of the raw field assumptions. Conditional agreement can be wrong.
  A direct counterexample overrides it. The learner can report sufficient
  grounds for an answer relative to its grammar.
* **Reuse** requires all sixteen independent input settings to be read.
  The learner records whether its earlier anticipation survived. It
  derives an executable Aessence concept from the verified evidence, using
  a sufficient composition when available and a complete table otherwise.
  If the classifier guessed incorrectly the new definition still reflects
  the host replies. The predicate can be used in both the classifier and
  the symbolic grammar of a later task. The next task starts with zero
  observations.

The predictor and rule learner see the same evidence. The test does
not establish that a neural network can discover and describe its own
internal representation. The classifier's weights are refitted locally.
The lasting memory is an aeXistence journal of events from which the
questions and their dependencies can be rebuilt. A withdrawal rebuilds
later explanations, preserves budget charges and invalidates pending
replies. Earlier observations survive under their own task IDs. A later
question may still be independently grounded after losing its explanation.

## Primary comparison after eight observations

For each of 128 curricula the learner paid for two full lessons on
disjoint pairs of fields, or 32 readings. This cost 4,096 readings for
the experienced banks and another 4,096 for the alternate banks. The
first twelve readings yielded an exact classifier on 170 of 256 teaching
tasks in the main banks and 157 of 256 in the alternate banks. All
definitions had to pass the same final check.

Each trial uses an isolated copy. The host gives one reply per chosen
setting. Only unseen rows count for utility, with +1 for correct, −2 for
wrong and zero for open. An exact completion requires every unseen row
to be correct. The combined forecast uses the conditional answer when
available and otherwise the classifier. There are 1,280 trials per family
and eight unseen rows per trial at the primary checkpoint.

| Related targets | Exact completions | Correct | Wrong | Open | Utility |
|---|---:|---:|---:|---:|---:|
| Fresh | 12 | 6,474 | 3,676 | 90 | −878 |
| Learned features in classifier only | 94 | 7,190 | 2,704 | 346 | 1,782 |
| Both learners, fresh questions | 392 | 8,514 | 1,330 | 396 | 5,854 |
| Both learners, own questions | 1,280 | 10,240 | 0 | 0 | 10,240 |
| Same-size alternate bank | 94 | 6,416 | 3,498 | 326 | −580 |

The first three rows receive identical observations. The classifier sees
identical features in rows two and three. The two experienced policies
have the same capability to predict. Changing only which questions they
ask gains 888 exact completions and 4,386 utility, with 888 paired utility
wins, 392 ties and no losses. The question order first differed on the
second reading in 1,050 trials. The symbolic policy alone left 34 answers
open, which the classifier filled correctly. A correct guess still has
no symbolic proof.

The arms share an upper bound on computation and the same observation
budget. Actual work differs. Four raw features give six candidate pairs,
six features give fifteen and the limit of twelve gives 66. Across the
related eight-reading batches the fresh classifier made 6,610 updates
and the experienced one made 6,476, each with a larger feature vector
in the latter case. Archive support counts sum the initial candidate
pairs across trials. Updates count the fit at each checkpoint. Neither
quantity measures elapsed time. Acquisition cost is additional to test
cost and comparisons here give no net lifetime savings estimate.

## Failure on different structure

| Eight readings | Fresh exact | Experienced exact | Alternate bank exact | Fresh utility | Experienced utility |
|---|---:|---:|---:|---:|---:|
| Related | 12 | 1,280 | 94 | −878 | 10,240 |
| Changed pairing | 8 | 94 | 1,280 | −1,074 | −690 |
| Unrelated | 3 | 2 | 1 | −5,100 | −4,875 |

The alternate bank contains exactly the relevant pairing for the shifted
targets. Exchanging the pairing reverses which bank wins. The two target
families share 88 cases within curricula. Across curricula the three
families contain 556, 574 and 1,264 distinct target tables respectively.
The task counts include repetitions. On unrelated tasks the experienced
symbolic forecasts alone made 2,410 mistakes. Consensus within a narrow
family is a poor guarantee outside it. There is also negative transfer
at smaller budgets. After four readings on the shifted family, experienced
utility was −3,666 versus −2,616 fresh.

## Exhaustive follow-up and a simpler solution

Enumerating six ordered partitions of four fields into two pairs and
ten essential Boolean operations at each of three positions gives 6,000
programs, including repeated operations. They correspond to 682 distinct
targets. After eight readings the combined learner completed all 6,000.
The symbolic learner alone completed 5,872 and left 128 individual rows
open. The classifier alone completed 1,600.

A control told that the two taught predicates suffice can ask once for
each joint reply, then use a four-entry table. It completed all 6,000
after **four** readings. This is the value of knowing which abstraction
applies. The general inquiry policy also considers raw fields and mixed
pairs, and receives no assurance about the correct pair.

## Limits and replay

This is bounded compositional transfer. The host defines the vocabulary,
measurement protocol, identity of a task and criterion. Learning to choose
the relevant concepts from a large collection remains open. The active
window takes the last eight complete definitions. Archive size, in-memory
history and restart work still grow with experience. There is no LLM, GPU
training, language understanding or claim of general intelligence here.

Run from `agi-model`. The [teaching guide](../README.md#teach-synthsapience-01)
also gives an interactive example.

```sh
nice -n 19 ionice -c 3 cargo run --release --locked --offline -j1 --example synthesis | diff -u studies/synthesis.txt -
nice -n 19 ionice -c 3 cargo run --release --locked --offline -j1 --example synthesis_cube | diff -u studies/synthesis_cube.txt -
nice -n 19 ionice -c 3 cargo test --release --locked --offline -j1 --all-targets -- --test-threads=1
```
