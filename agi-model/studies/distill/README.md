# Can selecting the questions improve a smaller language model?

**The student learned the supplied labels. These trials show no overall
advantage for adaptive selection.** On six previously unseen cases per
lesson, Qwen3 8B with the adaptive adapter matched DeepSeek Coder V2 16B
13 times out of 18. The same Qwen model with its adapter disabled matched
13 times. The fixed schedule got 14. These are three small tasks on one
split with one quantization per model. The teacher's size did not ensure
better judgments.

## Run locally

From the agi-model workspace, with the [local learner](../../README.md)
and [Golem](../../../golem/README.md#local-synthsapience) built, run one
of the following. Choose a new output directory for each experiment.
Each process uses one model at a time. Close other GPU sessions first
if memory is tight.

```sh
nice -n 19 ionice -c 3 golem synth --distill studies/distill/dock.json --state ./dock-run
nice -n 19 ionice -c 3 golem synth --distill-question "Should I take my camera on a day hike?" --state ./camera-run
nice -n 19 ionice -c 3 golem synth --apply-distilled 13 --state ./dock-run
```

The same options work with `target/release/talk`, except for replay
which uses `target/release/talk --apply-distilled ./dock-run 13`.
The installed local Ollama manifests supply deepseek-coder-v2:16b
and qwen3:8b. Override them with SYNTH_TEACHER_GGUF and SYNTH_GGUF.
The teacher must support local structured replies through llama-server.
The student requires the Qwen3 output projection and single-token
space-prefixed Yes and No. No model is downloaded and no hosted service
is called. The trial uses its own private directory and never opens
the chat journal.

The question-only route asks the student for four conditions and a
counterexample to their joint use. An alleged impossible combination
reopens the formulation, with a limit of three proposals. This check is
a model judgment. Even acceptance cannot guarantee that all cases
make sense. With a JSON lesson the human supplies the four conditions.
The optional teacher_context is seen only by the teacher during learning.
The output directory contains the full lesson in plaintext.

## What the experiment measures

Each setting is a number from 0 to 15. The first field is bit 0,
so 13 means yes, no, yes, yes. See the [frozen protocol](protocol.md).

* Aessence's Laws and field revision model rank splits of competing
  explanations. SynthSapience's Inquiry restricts the menu to the
  training set. After each teacher answer it revises the remaining
  candidates. The selector can challenge a conditional prediction
  against a wider field family. It never sees the test labels.
* Both policies receive six labels. The fixed order uses three
  complementary pairs. Each policy has an independent learner.
  The two policies share only identical teacher queries within a lesson.
  The three runs needed 25 distinct training answers across the two
  policies and 18 additional scoring answers. Counts refer to answered
  cases. Server retries and proposal generation are separate costs.
* The neural student gets only the public question, conditions and
  six input/label pairs. The Rust fitter uses the last hidden state
  of each training prompt to fit a rank-six Qwen output adapter for the
  two possible tokens. Both scales, zero and one, are decoded on all
  settings. The unedited predictions agreed across paired runs.
  Both arms replayed every training label in all three trials.
* Only after writing both prediction files does the host load the
  teacher again to score unseen inputs. Each forecast, its available
  grounds and the original question splits are retained. The test
  set is never fed back to the student. The scope of reuse is one
  exact question with the same four conditions. Replay uses only
  student.json, adaptive.gguf and the base model. The local file
  metadata must still match. Use trusted experiment directories.
  Neither adapter is automatically applied to unrelated conversation.

## Results

Counts below are matches to the teacher out of six unseen settings.
The classifier is SynthSapience's existing small trainable predictor.
Conditional counts include only answers settled by the current grammar.

| Trial | Base | Adaptive edit | Fixed edit | Adaptive classifier | Adaptive conditional |
| --- | ---: | ---: | ---: | ---: | --- |
| [Dock](dock-run.json) | 5 | 5 | 6 | 5 | 4 correct, 2 open |
| [Review](review-run.json) | 4 | 3 | 3 | 3 | 3 correct, 3 wrong |
| [Umbrella](umbrella-run.json) | 4 | 5 | 5 | 5 | 5 correct, 1 wrong |

**Against the independent rules**, the base got 10/12, the adaptive
student 7/12 and the fixed student 10/12. The teacher followed the
dock rule on every queried setting. On review it answered no where
the policy said yes on training settings 3, 9 and 12 and test setting
13. All three wrong training labels were in the adaptive set. A
mistaken answer can eliminate the correct rule early and change the
next question. Even perfect recall of those answers can hurt performance.

For example, the adaptive dock edit corrected setting 14 but lost
setting 7. Both have a release signature, and the difference in the
seal matters. Matching the original aggregate score hides the reversal.
Umbrella has no independent reference. The teacher said yes in some
covered cases, so improved imitation there does not establish better
judgment.

## Exploratory question design

The first [camera run](hike-run.json) used four weather descriptions
as if they could vary freely. Both adapters matched 6/6, compared
with 1/6 on the base. This is a failed design. The first review
prompt then [rejected three proposals](declined.json), confusing shared
relevance with logical dependence. Asking for an impossible configuration
produced a [new assessment](camera-formulation.json) of conditions about
photo opportunities, camera readiness, bag space and weather. In this
[exploratory rerun](camera-run.json), the base scored 4/6, adaptive
2/6 and fixed 3/6. None of these development runs enter the primary
comparison. Human review of the proposed domain remains important.

## Recheck

```sh
nice -n 19 ionice -c 3 cargo test --release --locked --offline -j1 --bin talk distill::
```

The offline replay checks every adaptive choice, including all 64
possible six-answer histories for exclusion of hidden inputs. It
reconstructs the conditional grounds and scores the saved neural
predictions. A fresh GPU run is needed to reproduce the actual weight
fits. The archives store predictions and answers, with no model weights.
