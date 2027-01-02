# When should the learner question its priorities?

Reuse the two independent 112-table composition families from the
[attention study](../attention/README.md). In each episode one of two
target inputs matters. Pair each of the six goals with its cyclic
successor. Include both roles of each pair. The target rule and the
priority are independent. Compare prior odds 1:1 and 3:1 favoring the
first goal. Count every table and profile with the specified mass.

Try budgets 3, 4 and 5. A question can reveal an ordinary training
reply or ask once which goal matters. Either costs one turn. A priority
reply is truthful, supplies no evidence about the target table and
cannot be repeated. Compare the following policies.

* Commit to the first goal throughout.
* Optimize for both weighted possibilities without checking.
* Check first and then optimize for the confirmed goal.
* Allow an adaptive check at any time, including never.
* Give the goal for free at the start as an upper bound.

Minimize the total number of unsettled intended goals, then total
calls. Stop on a tie with stopping. Prefer an ordinary question to
an equally good check and take the first ordinary tie in menu order.
Record settled goals, total calls, checks, deferred checks and the
advantage over picking the better of checking first and never
checking per setting before the first reply. Keep the results for
every budget. This is a finite decision experiment with supplied
alternatives and prior odds. The learner must never see the intended
profile except through the paid reply or in the free control.
