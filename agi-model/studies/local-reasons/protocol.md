# Can six answers reveal sufficient reasons?

The teacher supplies one Boolean per question. No masks or rule text
enter the learner. The learner assumes that in each of the 16 settings
some two or fewer field values fix the answer. The fields may differ
across settings. Keep only the complete tables satisfying that assumption
and all replies. A derived answer requires agreement of every survivor.
An empty family withdraws every inference. Keep every smallest common
sufficient mask for each settled setting, even when it needs more than
two fields to work across all survivors.

Keep the previous menu and held-out inputs 1, 2, 7, 8, 13, 14.
Choose six distinct menu questions adaptively by minimizing the sum of
open held-out predictions over all admissible tables, then open predictions
on the full domain. Prefer an even split and then the original menu order.
Compare the same inference after the fixed six questions and after
the previous adaptive selector. Also report the previous two-field
learner on the new questions. Run every admissible table and grade
every excluded table separately for wrong conditional answers and
detected contradictions. Keep holdout settings visible as goals only.

For the local Qwen3 8B study use three new lessons. Field 0 is the
least significant bit. In gallery, if 2 then 0 else 3. In crossing,
either 0 and 1 or 2 and 3. In relay, at least two of 0, 1 and 2.
In each case field values are positive as named in the lesson.
On the same six questions compare direct fitting and fitting with
all conditionally settled extra menu examples. Never train on a
held-out input. Grade the unedited and both adapted models on original,
reversed and True/False presentations. Report correctness across
all three, conditional coverage and errors, and a hybrid using the
expanded adapter only on open cases. No tuning on this set.
