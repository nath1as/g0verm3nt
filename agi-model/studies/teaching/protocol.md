# Teaching with sufficient reasons

Freeze these lessons and this protocol before collecting teacher labels.
Reuse the six training inputs chosen by the existing adaptive policy on
each fresh lesson. The old dock and review trials are diagnostic only.
Compare on the same six unseen inputs 1, 2, 7, 8, 13 and 14 per lesson.
Keep original labels, training errors, regression cases and abstentions.

Independent answer keys use zero-based field indices, starting with the
least significant bit. Lantern is field 1 XOR 2. Stamp is 0 AND NOT 3.
Choir requires a majority of 0, 2 and 3. Include choir even though it
falls outside the current two-field grammar.

Compare original Qwen3 8B, the existing adaptive edit from DeepSeek
Coder V2 16B, a direct edit from my six corrected labels on exactly the
same settings, and another edit augmented by my sufficient reasons.
A reason names the fields whose values suffice for this answer. Each
reason can license additional training cases outside the six held-out
settings. Never send the rule, the reason text or the test labels to Qwen.
The reason arm gets more information. Count the fields and derived rows.
Score the neural edits alone and separately test an explicit rule that
uses a matching reason when available and the last edit otherwise.
Log reason coverage and exceptions. No test feedback into fitting.

Distinguish a wrong teacher label, lack of coverage by reasons and
a neural prediction at odds with a valid reason. Test independent
keys only after all predictions are saved. This is a finite diagnosis
on synthetic rules, with no claims about open-ended reasoning.
