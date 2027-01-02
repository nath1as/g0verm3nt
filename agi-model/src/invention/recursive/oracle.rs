//! Independent scalar reference for the layered recursive invention search.
//!
//! This oracle deliberately evaluates every row and every truth table rather
//! than sharing the packed implementation's counting or candidate machinery.

use super::*;

#[derive(Clone)]
struct Scored {
    rule: Rule,
    output: Vec<bool>,
}

fn better_order(a: &Rule, b: &Rule) -> std::cmp::Ordering {
    b.utility
        .cmp(&a.utility)
        .then_with(|| a.terms.len().cmp(&b.terms.len()))
        .then_with(|| a.terms.cmp(&b.terms))
        .then_with(|| a.table.cmp(&b.table))
}

fn evaluate(columns: &[Vec<bool>], errors: &[bool], terms: Vec<usize>, table: u8) -> Scored {
    let mut utility = 0i64;
    let mut output = Vec::with_capacity(errors.len());
    for (row, &error) in errors.iter().enumerate() {
        let code = terms.iter().enumerate().fold(0usize, |code, (bit, &term)| {
            code | (usize::from(columns[term][row]) << bit)
        });
        let withhold = table & (1 << code) != 0;
        output.push(withhold);
        if !withhold {
            utility += if error { -2 } else { 1 };
        }
    }
    Scored {
        rule: Rule {
            terms,
            table,
            utility,
        },
        output,
    }
}

fn supported(columns: &[Vec<bool>], errors: &[bool], terms: &[usize]) -> bool {
    let mut counts = vec![0usize; 1usize << terms.len()];
    for (row, _) in errors.iter().enumerate() {
        let code = terms.iter().enumerate().fold(0usize, |code, (bit, &term)| {
            code | (usize::from(columns[term][row]) << bit)
        });
        counts[code] += 1;
    }
    counts.into_iter().all(|count| count >= 8)
}

fn candidates(
    columns: &[Vec<bool>],
    errors: &[bool],
    pairs: impl IntoIterator<Item = Vec<usize>>,
    include_constant: bool,
) -> Vec<Scored> {
    let mut result = Vec::new();
    if include_constant {
        let released = evaluate(columns, errors, Vec::new(), 0);
        let withheld = evaluate(columns, errors, Vec::new(), 1);
        // A zero utility constant releases on the specified tie.
        result.push(if released.rule.utility >= withheld.rule.utility {
            released
        } else {
            withheld
        });
    }
    for terms in pairs {
        if !supported(columns, errors, &terms) {
            continue;
        }
        let table_count = 1u16 << (1usize << terms.len());
        let best = (0..table_count)
            .map(|table| evaluate(columns, errors, terms.clone(), table as u8))
            .min_by(|a, b| {
                b.rule
                    .utility
                    .cmp(&a.rule.utility)
                    .then_with(|| a.rule.table.cmp(&b.rule.table))
            })
            .expect("a term set has at least one truth table");
        result.push(best);
    }
    result.sort_by(|a, b| better_order(&a.rule, &b.rule));
    result
}

/// Row-by-row reference implementation of `grow`.
fn scalar_grow(raw: &[Vec<bool>], errors: &[bool], depth: usize, width: usize) -> Vec<Rule> {
    assert!(raw.iter().all(|column| column.len() == errors.len()));
    if depth == 0 || width == 0 {
        return Vec::new();
    }
    let mut columns = raw.to_vec();
    let mut selected = Vec::new();
    let mut selected_outputs: Vec<Vec<bool>> = Vec::new();
    let mut newest: Vec<usize> = Vec::new();

    for layer in 0..depth {
        let pairs = if layer == 0 {
            let mut first = Vec::new();
            for i in 0..raw.len() {
                first.push(vec![i]);
            }
            for i in 0..raw.len() {
                for j in i + 1..raw.len() {
                    first.push(vec![i, j]);
                }
            }
            first
        } else {
            let mut later = Vec::new();
            for j in newest.iter().copied() {
                for i in 0..j {
                    later.push(vec![i, j]);
                }
            }
            later
        };
        let mut pool = candidates(&columns, errors, pairs, layer == 0);
        let mut next = Vec::new();
        let mut next_indices = Vec::new();
        for candidate in pool.drain(..) {
            if selected_outputs.contains(&candidate.output)
                || next
                    .iter()
                    .any(|item: &Scored| item.output == candidate.output)
            {
                continue;
            }
            next_indices.push(columns.len());
            columns.push(candidate.output.clone());
            next.push(candidate);
            if next.len() == width {
                break;
            }
        }
        if next.is_empty() {
            break;
        }
        newest = next_indices;
        for candidate in next {
            selected_outputs.push(candidate.output.clone());
            selected.push(candidate.rule);
        }
        if newest.len() < width {
            break;
        }
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compare(columns: &[Vec<bool>], errors: &[bool], depth: usize, width: usize) {
        let expected = scalar_grow(columns, errors, depth, width);
        assert_eq!(expected, super::super::grow(columns, errors, depth, width));
    }

    fn nested(rows: usize) -> (Vec<Vec<bool>>, Vec<bool>) {
        let mut columns = vec![vec![false; rows]; 3];
        let mut errors = vec![false; rows];
        for row in 0..rows {
            let a = row % 2 == 1;
            let b = row % 4 >= 2;
            let c = row % 8 >= 4;
            columns[0][row] = a;
            columns[1][row] = b;
            columns[2][row] = c;
            errors[row] = (a && b) ^ c;
        }
        (columns, errors)
    }

    #[test]
    fn degenerate_inputs_and_empty_searches_match() {
        compare(&[], &[], 4, 3);
        compare(&[vec![false; 7]], &[false; 7], 3, 2);
        compare(&[vec![true; 32]], &[true; 32], 0, 4);
        compare(&[vec![true; 32]], &[false; 32], 3, 0);
    }

    #[test]
    fn nested_layers_match_scalar_replay() {
        for rows in [32, 48, 64, 96] {
            let (columns, errors) = nested(rows);
            for depth in [1, 2, 3] {
                for width in [1, 2, 4] {
                    compare(&columns, &errors, depth, width);
                }
            }
        }
    }

    #[test]
    fn word_boundaries_match_scalar_replay() {
        for rows in [63, 64, 65] {
            let (columns, errors) = nested(rows);
            compare(&columns, &errors, 2, 2);
        }
    }
}

#[test]
fn shared_ancestors_and_all_minimum_reasons_survive_compaction() {
    use Argument::{Learned, Primitive};
    let step = |arguments: Vec<Argument>, table| {
        let concept = Rule {
            terms: (0..arguments.len()).collect(),
            table,
            utility: 0,
        }
        .concept()
        .unwrap();
        Step {
            arguments,
            table,
            concept,
        }
    };
    let q = |x| Primitive(Question::Current(x));
    let graph = vec![
        step(vec![q(7)], 2), // unused
        step(vec![q(0), q(1)], 8),
        step(vec![Learned(1), q(2)], 14),
        step(vec![Learned(1), q(3)], 14),
        step(vec![Learned(2), Learned(3)], 8),
    ];
    let program = compact(graph, 4);
    assert_eq!(program.len(), 4);
    let compiled = CompiledJudgment::build(&program).unwrap().unwrap();
    assert_eq!(compiled.questions().len(), 4);
    let expected = |x: u64| (x & 3) == 3 || (x & 12) == 12;
    for x in 0..16 {
        assert_eq!(compiled.concept().eval(x).unwrap(), expected(x));
        let masks: Vec<_> = (0u16..16)
            .filter(|&m| {
                (0..16).all(|y| ((x ^ y) & u64::from(m)) != 0 || expected(x) == expected(y))
            })
            .collect();
        let minimum = masks.iter().map(|m| m.count_ones()).min().unwrap();
        let winners: Vec<_> = masks
            .into_iter()
            .filter(|m| m.count_ones() == minimum)
            .map(|mask| Reason {
                mask,
                values: x as u16 & mask,
            })
            .collect();
        assert_eq!(compiled.reasons(x).unwrap(), winners);
    }
}

#[test]
fn oversized_programs_keep_the_graph_evaluator() {
    use Argument::{Learned, Primitive};
    let mut graph = Vec::new();
    for i in 0..11 {
        let q = Primitive(Question::Recent {
            signal: 8,
            window: 16,
            minimum: i + 1,
        });
        let (arguments, table) = if i == 0 {
            (vec![q], 2)
        } else {
            (vec![Learned(i as usize - 1), q], 14)
        };
        let concept = Rule {
            terms: (0..arguments.len()).collect(),
            table,
            utility: 0,
        }
        .concept()
        .unwrap();
        graph.push(Step {
            arguments,
            table,
            concept,
        });
    }
    assert!(CompiledJudgment::build(&graph).unwrap().is_none());
    let mut replies = Vec::new();
    super::evaluate(&graph, 0, std::iter::empty(), &mut replies).unwrap();
    assert_eq!(replies, vec![false; 11]);
    let e = Event {
        word: 256,
        withdrawn: Arc::new(std::sync::OnceLock::new()),
    };
    super::evaluate(&graph, 0, std::iter::once(&e), &mut replies).unwrap();
    assert_eq!(replies, vec![true; 11]);
}
