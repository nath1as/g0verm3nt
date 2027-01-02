//! Small exhaustive reference search for Boolean release rules.
//!
//! This intentionally uses scalar row-by-row evaluation so tests for the
//! bitset learner can compare against an implementation with different
//! mechanics.

use super::*;

/// Find the highest-utility rule using at most two questions.
///
/// Each question column and `errors` must have the same number of rows.
/// A rule withholds a row when its truth-table entry is true. For nonconstant
/// rules, every input code must occur at least eight times.
pub fn search(columns: &[Vec<bool>], errors: &[bool], max_terms: usize) -> Rule {
    let mut best = score_rule(columns, errors, Vec::new(), 0);
    let constant_true = score_rule(columns, errors, Vec::new(), 1);
    if better(&constant_true, &best) {
        best = constant_true;
    }

    let max_terms = max_terms.min(2).min(columns.len());
    if max_terms >= 1 {
        for first in 0..columns.len() {
            let terms = vec![first];
            if sufficiently_supported(columns, errors, &terms) {
                for table in 0..(1u8 << (1usize << terms.len())) {
                    let candidate = score_rule(columns, errors, terms.clone(), table);
                    if better(&candidate, &best) {
                        best = candidate;
                    }
                }
            }
        }
    }

    if max_terms >= 2 {
        for first in 0..columns.len() {
            for second in (first + 1)..columns.len() {
                let terms = vec![first, second];
                if sufficiently_supported(columns, errors, &terms) {
                    for table in 0..(1u8 << (1usize << terms.len())) {
                        let candidate = score_rule(columns, errors, terms.clone(), table);
                        if better(&candidate, &best) {
                            best = candidate;
                        }
                    }
                }
            }
        }
    }

    best
}

fn sufficiently_supported(columns: &[Vec<bool>], errors: &[bool], terms: &[usize]) -> bool {
    let codes = 1usize << terms.len();
    let mut counts = vec![0usize; codes];
    for (row, _) in errors.iter().enumerate() {
        let code = terms.iter().enumerate().fold(0usize, |code, (bit, &term)| {
            code | ((columns[term][row] as usize) << bit)
        });
        counts[code] += 1;
    }
    counts.into_iter().all(|count| count >= 8)
}

fn score_rule(columns: &[Vec<bool>], errors: &[bool], terms: Vec<usize>, table: u8) -> Rule {
    let mut utility = 0i64;
    for (row, &error) in errors.iter().enumerate() {
        let code = terms.iter().enumerate().fold(0usize, |code, (bit, &term)| {
            code | ((columns[term][row] as usize) << bit)
        });
        if (table >> code) & 1 == 0 {
            utility += if error { -2 } else { 1 };
        }
    }
    Rule {
        terms,
        table,
        utility,
    }
}

fn better(candidate: &Rule, incumbent: &Rule) -> bool {
    candidate.utility > incumbent.utility
        || (candidate.utility == incumbent.utility
            && (candidate.terms.len() < incumbent.terms.len()
                || (candidate.terms.len() == incumbent.terms.len()
                    && (candidate.terms < incumbent.terms
                        || (candidate.terms == incumbent.terms
                            && candidate.table < incumbent.table)))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic(rows: usize, pattern: usize) -> (Vec<Vec<bool>>, Vec<bool>) {
        let mut columns = vec![vec![false; rows]; 5];
        let mut errors = vec![false; rows];
        for row in 0..rows {
            let a = (row / 2) % 2 == 1;
            let b = (row / 4) % 2 == 1;
            let c = (row / 8) % 2 == 1;
            columns[0][row] = a;
            columns[1][row] = b;
            columns[2][row] = c;
            columns[3][row] = (row.wrapping_mul(17) + 3) % 7 < 3;
            columns[4][row] = row % 3 == 0;
            errors[row] = match pattern {
                0 => a && b,
                1 => a ^ b,
                2 => !a && b,
                3 => row % 11 < 4,
                _ => false,
            };
        }
        (columns, errors)
    }

    #[test]
    fn scalar_search_is_deterministic_at_word_and_longer_boundaries() {
        for rows in [63, 64, 65, 127, 128, 129, 257] {
            for pattern in 0..5 {
                let (columns, errors) = synthetic(rows, pattern);
                for max_terms in [1, 2] {
                    let expected = search(&columns, &errors, max_terms);
                    assert_eq!(expected, super::super::search(&columns, &errors, max_terms));
                    assert_eq!(expected, search(&columns, &errors, max_terms));
                    assert!(expected.terms.len() <= max_terms);
                    assert!(expected.terms.windows(2).all(|pair| pair[0] < pair[1]));
                }
            }
        }
    }

    #[test]
    fn constants_are_always_available_and_ties_prefer_fewer_terms() {
        let (columns, errors) = synthetic(7, 3);
        let rule = search(&columns, &errors, 2);
        assert!(rule.terms.is_empty());
        let released = errors.iter().filter(|&&error| !error).count() as i64;
        let wrong = errors.iter().filter(|&&error| error).count() as i64;
        assert_eq!(rule.utility, (released - 2 * wrong).max(0));

        let (columns, errors) = synthetic(64, 4);
        assert_eq!(
            search(&columns, &errors, 2),
            Rule {
                terms: vec![],
                table: 0,
                utility: 64
            }
        );
    }

    #[test]
    fn balanced_xor_selects_a_two_question_table() {
        let rows = 128;
        let mut columns = vec![vec![false; rows]; 2];
        let mut errors = vec![false; rows];
        for row in 0..rows {
            let a = row % 2 == 1;
            let b = (row / 2) % 2 == 1;
            columns[0][row] = a;
            columns[1][row] = b;
            errors[row] = a ^ b;
        }
        let rule = search(&columns, &errors, 2);
        assert_eq!(rule.terms, vec![0, 1]);
        assert_eq!(rule.table, 0b0110);
        assert_eq!(rule.utility, 64);
        assert_eq!(rule, super::super::search(&columns, &errors, 2));
    }
}
