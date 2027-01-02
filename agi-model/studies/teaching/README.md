# What did the student learn from a reason?

Qwen3 8B got 16 of 18 unseen cases right after training on examples
derived from supplied reasons. Only 10 stayed correct in all three
presentations. **Treat a neural answer as a prediction.** An explicit
reason can also answer the question directly within its declared scope.

## Matched trials

We committed the [protocol and answer keys](protocol.md) in `94f161c`
before collecting labels. Each fresh lesson had six adaptive questions,
four other eligible settings and six held-out settings. We preserved
the adaptive inputs even when correcting a teacher answer would have
changed the next question. The fixed schedule is a separate control.
Each cell counts correct answers against the independent key.

| Lesson | Unedited | DeepSeek adaptive | DeepSeek fixed | Corrected six | Expanded ten | Supplied rule with neural fallback |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Lantern | 4 | 2 | 4 | 5 | 6 | 6 |
| Stamp | 1 | 5 | 5 | 5 | 6 | 6 |
| Choir | 4 | 3 | 3 | 3 | 4 | 6 |
| Total out of 18 | 9 | 10 | 12 | 13 | 16 | 18 |

The two corrected arms train separate local output adapters. Both
replayed every fitting case. I supplied 18 answers with 32 required
field positions across their reasons. These reasons licensed another
12 training cases. Qwen saw the resulting labels, never the rule text.
This experiment gives the expanded arm extra information and more
training rows. It cannot separate those effects. The last column used
a matching rule on every test case, so all 18 answers came from
the supplied knowledge. The model did not discover those rules.

## Where it failed

* **Teacher errors.** DeepSeek Coder V2 16B received the rule in words.
  It mislabeled lantern inputs 11, 5 and 6. It answered no to every
  adaptive choir question, missing inputs 11, 5 and 12. It also missed
  three of the 18 held-out cases. Agreement with this teacher can
  reward a mistake.
* **Transfer errors.** The stamp teacher supplied six correct labels,
  yet the direct adapter missed input 13. Expansion fixed it. On choir,
  the expanded adapter correctly accepted rows 5 and 12, then rejected
  rows 7 and 14. The only change in each pair was the stage turning
  green. The same two instruments still sounded.
* **Limits of inference.** Using only the six corrected labels, the
  Aessence learner settled all 12 lantern and stamp cases correctly
  conditional on its two-field rule family. It left all six choir
  cases open. The choir majority depends on three fields globally,
  though any two sounding instruments suffice locally for yes.
  Two silent instruments likewise suffice for no.
* **Prior lessons.** The old dock and review trials were diagnostics.
  On dock, unedited, adaptive, corrected and expanded each scored 5/6.
  On review they scored 5, 2, 6 and 6. Neither lesson enters the fresh total.

## Presentation audit

After the matched trial we replayed the same frozen adapters with the
field order reversed or with True and False replacing Yes and No on
input. The output choice stayed Yes or No. No refitting took place.
These are repeated views of 18 cases. The last column requires a
correct prediction under all three renderings of the same case.

| Qwen | Original | Reversed | True and False | All three |
| --- | ---: | ---: | ---: | ---: |
| Unedited | 9 | 13 | 9 | 7 |
| Corrected six | 13 | 12 | 12 | 6 |
| Expanded ten | 16 | 13 | 14 | 10 |

The expanded adapter tied the unedited model when we reversed the
fields. A useful next test would hold training size fixed and compare
random examples with pairs that vary one irrelevant field. Reserve
fresh rules and unseen renderings for grading. Ask a teacher to defend
a proposed reason on a setting that could refute it before reusing it.
This small synthetic trial measures one binary decision per adapter.
It says little about unrestricted conversation.

## Teach a lesson

From agi-model with the [local models and Golem](../distill/README.md)
available, use a fresh directory per run. Only the first command needs
the DeepSeek teacher. The second uses the supplied examples directly.

```sh
nice -n 19 ionice -c 3 golem synth --distill studies/teaching/choir.json --state ./choir-raw
nice -n 19 ionice -c 3 golem synth --distill studies/teaching/choir-taught.json --state ./choir
golem synth --apply-distilled 7 --state ./choir
nice -n 19 ionice -c 3 target/release/talk --audit-teaching ./choir
```

[Choir](choir-taught.json) has a question, four ordered fields and six
distinct examples from inputs 0, 3, 4, 5, 6, 9, 10, 11, 12 and 15.
Field 0 is the least significant bit. The example
`{"input":5,"answer":true,"requires":[0,2]}` says that fields 0 and 2
having their values from row 5 suffices for yes regardless of the other
fields. An empty list asserts an unconditional answer. List all four
indices to restrict the answer to one exact setting.

The host rejects contradictory reasons across all 16 settings, including
overlaps outside training. It cannot verify a consistent but false rule.
It derives training labels only on the ten eligible settings. A covered
application reports the source row and facts without starting inference.
An uncovered application reports that it uses the adapter's prediction.
Keep the original weights and adapter in place for identity checks.
These private experiments do not change the default chat model or journal.

The [matched archive](runs.ndjson) and [presentation archive](presentation.ndjson)
store predictions separately from grading. To recheck the question
sequence, derived cases, scores and presentation changes without a GPU, run

```sh
nice -n 19 ionice -c 3 cargo test --locked --offline -j1 --bin talk distill::
```
