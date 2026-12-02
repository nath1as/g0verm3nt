# Our own apperception model: plan

*Plan, 2026-12-02. Decided by the owner after the Needle spike: design our own small model for apperception rather than depend on one whose engine is closed. This is a plan of stages, not a build spec; each stage gets its own spec when it starts. Background: `ARCHITECTURE.md` section 11 and `research/needle-spike/REPORT.md`.*

## 1. Why our own

Needle showed the shape is right and the cost is tiny (80 MB, tens of milliseconds on a CPU). It also showed what we would not control: a closed engine we cannot audit or rebuild, a file format tied to its version, confidence that was erratic and disappears after fine-tuning, embeddings that did not separate related from unrelated text, and nothing for free-text chores. Apperception is the part of the mind most able to make it wrong unnoticed, so it is the part we should own completely: weights, runtime, training data and evaluation.

Needle stays in the picture as a **baseline to beat** and a reference point, not as a dependency.

## 2. What it has to do

Taken from the decision kinds in `ARCHITECTURE.md` 11.3 and the gaps the spike found.

| Requirement | Detail |
|---|---|
| Closed-set choice | Pick one of a small set of options described in a line each (agent types, model tiers, threads, yes/no/unsure), or "none" |
| **Calibrated confidence** | A probability that means what it says, per decision kind, because "doubt goes up" and "ask instead of allow" both hang on it. Calibration is measured and kept through fine-tuning |
| Embeddings that separate | For matching a request to threads, skills and memory; evaluated on our own pairs, not assumed |
| Typed extraction | A few fields from a sentence, output always valid |
| Small and fast on a CPU | Tens of megabytes, tens of milliseconds, no GPU; runs in the daemon and in golem |
| A runtime we own | Inference in Rust inside our binaries, from an open, documented weight format. No closed engine, no foreign C++ runtime to ship |
| Trainable on our record | Improves from recorded decisions and their outcomes; training runs locally or on our own machines |
| Not required | Free-text chores (titles, summaries). Those stay with a cheap hosted model unless a later stage shows the small model can do them |

## 3. Stages

Each stage is useful by itself and is only started when the one before has been measured.

### Stage 0: the record (already planned)
The apperception interface and the decision record (`ARCHITECTURE.md` 11.6 step 1). Every question, its options, who answered (rules, hosted flash model, Needle in a test arm), the confidence, and later the outcome. Nothing can be trained or judged without it.

### Stage 1: our heads on an open encoder
The quickest thing that is honestly ours: take a small open text encoder under a permissive licence, run it with a Rust inference library, and train **our own small heads** on top (one classification head per decision kind, a projection for matching), on the record plus labels distilled from a strong model. Weights and runtime are ours; only the frozen encoder is borrowed.
- Outcome: a measured answer to "does a small model beat the rules, and by how much, per decision kind", with calibrated confidence from day one.
- Size of work: weeks, not months. No large training runs.

### Stage 2: a distilled compact model
One compact model of our own that does choice, matching and extraction together, trained by distillation: a strong model that sees everything produces the labels, the small model learns to give the same answer from the little it is shown (the recipe noted in `docs/research/2611.39952-active-vision-transformers.md`, idea 11). Trained from an open small base or from scratch, depending on what stage 1 showed.
- Outcome: one file, one runtime, all decision kinds; replaces the stage 1 heads where it is better.
- Needs: a training set large enough to matter, which means months of recorded use or a synthetic set built with a strong model; some GPU time.

### Stage 3: research
The owner's ideas on model design (representations rather than tokens, concepts linked to concepts, weights that change while running) belong here, with apperception as the test bed: small, closed-set, measurable, and with a record that grows every day. Not scheduled; started only when stage 2 gives a baseline to compare against.

## 4. How it is judged

Per decision kind, on recorded questions it has not seen:
- agreement with what turned out right (the outcome), not merely with the teacher;
- calibration (when it says 80%, it is right about 80% of the time);
- latency and memory on a plain CPU;
- against four others: the rules alone, a hosted flash model, Needle, and the previous stage.

A stage replaces what is in use only for the decision kinds where it is measurably better, and only with the experiment of `AGATHO-METRICS.md` section 6 showing no loss of quality in the mind's work.

## 5. Data and consent

The record holds requests and option lists, which are the user's words. Training uses the owner's own record first. A hosted user's record is used only if that user agreed, and never leaves our machines; nothing is uploaded to a third party's training platform.

## 6. Open questions

1. Which open encoder for stage 1 (licence, size, quality on short technical text). To be chosen by a short comparison when stage 1 starts.
2. Which Rust inference library, or a minimal runtime of our own for one fixed architecture.
3. Whether a hosted tenant's apperception runs on our servers (a cost per tenant) or on the user's machine through golem (free, private, but absent when golem is closed).
