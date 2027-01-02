# Local question-driven distillation

First comparison, specified before generating labels. Run dock, review and
umbrella without changing the learner between tasks. Keep failures. Each
case has four named predicates and sixteen possible settings, little-endian.
Only the teacher receives the additional context. The first two cases have
independent reference rules, bit 0 AND bit 2 and bit 1 OR bit 3. Umbrella
has no supplied answer key. Treat model agreement separately from truth.

Reserve settings 1, 2, 7, 8, 13 and 14 for testing. Obtain six training
answers per policy. Compare Aessence's next split with the fixed balanced
sequence 0, 15, 3, 12, 5, 10. Share identical teacher requests and count
both the per-policy cost and actual teacher calls. Freeze predictions
before obtaining holdout labels. Record unedited Qwen3, each weight edit,
and Aessence's conditional and classifier forecasts separately. Preserve
abstentions, overconfident errors, training failures and duplicate calls.
No selecting the better policy after testing. No promotion to conversation
memory. A local adapter remains experimental even if all six tests pass.
