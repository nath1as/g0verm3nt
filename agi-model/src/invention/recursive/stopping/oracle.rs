use super::*;

#[derive(Clone, Debug)]
enum OracleTree {
    Leaf(bool),
    Branch {
        bit: usize,
        when_false: Box<OracleTree>,
        when_true: Box<OracleTree>,
    },
}

#[derive(Clone, Debug)]
struct OraclePlan {
    tree: OracleTree,
    weighted_cost: u128,
    first_bit: Option<usize>,
}

// Deliberately scalar and non-memoized: enumerate every available first bit
// recursively, then choose minimum weighted query cost and smallest bit on ties.
fn exhaustive(labels: &[bool], weights: &[u64], region: &[usize], available: u16) -> OraclePlan {
    let first_label = labels[region[0]];
    if region.iter().all(|&code| labels[code] == first_label) {
        return OraclePlan {
            tree: OracleTree::Leaf(first_label),
            weighted_cost: 0,
            first_bit: None,
        };
    }

    let mut best: Option<OraclePlan> = None;
    for bit in 0..16 {
        let flag = 1u16 << bit;
        if available & flag == 0 {
            continue;
        }
        let mut false_region = Vec::new();
        let mut true_region = Vec::new();
        for &code in region {
            if code & (1usize << bit) == 0 {
                false_region.push(code);
            } else {
                true_region.push(code);
            }
        }
        if false_region.is_empty() || true_region.is_empty() {
            continue;
        }

        let next = available & !flag;
        let left = exhaustive(labels, weights, &false_region, next);
        let right = exhaustive(labels, weights, &true_region, next);
        let region_weight: u128 = region.iter().map(|&code| u128::from(weights[code])).sum();
        let candidate = OraclePlan {
            weighted_cost: region_weight + left.weighted_cost + right.weighted_cost,
            first_bit: Some(bit),
            tree: OracleTree::Branch {
                bit,
                when_false: Box::new(left.tree),
                when_true: Box::new(right.tree),
            },
        };
        let replace = best.as_ref().is_none_or(|current| {
            candidate.weighted_cost < current.weighted_cost
                || (candidate.weighted_cost == current.weighted_cost
                    && candidate.first_bit < current.first_bit)
        });
        if replace {
            best = Some(candidate);
        }
    }
    best.expect("nonuniform region must have a separating available bit")
}

fn tree_result(tree: &OracleTree, code: usize) -> (bool, u16, u16) {
    match tree {
        OracleTree::Leaf(value) => (*value, 0, 0),
        OracleTree::Branch {
            bit,
            when_false,
            when_true,
        } => {
            let flag = 1u16 << bit;
            let (value, mask, true_bits) = if code & (1usize << bit) == 0 {
                tree_result(when_false, code)
            } else {
                tree_result(when_true, code)
            };
            (
                value,
                mask | flag,
                true_bits | (if code & (1usize << bit) != 0 { flag } else { 0 }),
            )
        }
    }
}

fn check_case(labels: &[bool], weights: &[u64]) {
    assert_eq!(labels.len(), weights.len());
    assert!(!labels.is_empty());
    assert!(weights.iter().all(|&weight| weight >= 1));
    let n = labels.len().trailing_zeros() as usize;
    assert_eq!(
        1usize << n,
        labels.len(),
        "input count must be a power of two"
    );
    assert!(n <= 16);

    let region: Vec<usize> = (0..labels.len()).collect();
    let available = if n == 16 { u16::MAX } else { (1u16 << n) - 1 };
    let oracle = exhaustive(labels, weights, &region, available);
    let plan = Plan::build(labels, weights);

    let mut actual_weighted_cost = 0u128;
    for code in 0..labels.len() {
        let expected = tree_result(&oracle.tree, code);
        let mut visited = Vec::new();
        let actual = plan.run(|bit| {
            assert!(!visited.contains(&bit));
            visited.push(bit);
            code & (1usize << bit) != 0
        });
        assert_eq!(visited.first().copied(), oracle.first_bit);
        assert_eq!(visited.len(), actual.1.count_ones() as usize);
        assert_eq!(actual, expected, "wrong replay for code {code:#b}");
        assert_eq!(actual.0, labels[code], "wrong answer for code {code:#b}");
        assert_eq!(
            actual.2 & !actual.1,
            0,
            "true bits must be a subset of probe mask"
        );
        actual_weighted_cost += u128::from(weights[code]) * u128::from(actual.1.count_ones());

        // Every completion consistent with the returned observations must
        // retain the same label, so the plan has enough evidence to stop.
        for (other, &label) in labels.iter().enumerate() {
            if (other as u16 & actual.1) == actual.2 {
                assert_eq!(label, actual.0, "counterfactual completion disagrees");
            }
        }
    }
    assert_eq!(
        actual_weighted_cost, oracle.weighted_cost,
        "not minimum weighted cost"
    );
}

#[test]
fn exhaustive_oracle_covers_all_three_input_bit_functions() {
    let uniform = vec![1; 8];
    let asymmetric_a = vec![1, 9, 2, 8, 3, 7, 4, 6];
    let asymmetric_b = vec![11, 2, 10, 3, 9, 4, 8, 5];
    for table in 0u16..256 {
        let labels: Vec<bool> = (0..8).map(|code| table & (1 << code) != 0).collect();
        for weights in [&uniform, &asymmetric_a, &asymmetric_b] {
            check_case(&labels, weights);
        }
    }
}

#[test]
fn constants_and_zero_bit_input_stop_without_queries() {
    check_case(&[false], &[1]);
    check_case(&[true], &[17]);
    check_case(&[false; 8], &[1, 2, 3, 4, 5, 6, 7, 8]);
    check_case(&[true; 8], &[8, 7, 6, 5, 4, 3, 2, 1]);
}

#[test]
fn asymmetric_functions_check_ties_and_redundant_reads() {
    let weights = [1, 8, 3, 7, 2, 9, 4, 6];
    let functions: [Vec<bool>; 4] = [
        (0usize..8).map(|code| code.count_ones() % 2 == 1).collect(),
        (0..8).map(|code| code & 0b011 != 0).collect(),
        (0..8).map(|code| code & 0b101 == 0b101).collect(),
        (0..8).map(|code| code == 0 || code == 7).collect(),
    ];
    for labels in &functions {
        check_case(labels, &weights);
    }
}

#[test]
fn stops_depend_on_disagreements_only_and_cover_unseen_suffixes() {
    // At step 1, bit 0 is known. Rows 0 and 4 agree with continuation.
    // The eight disagreements on row 2 also decide unseen row 6.
    let tables = [
        vec![false; 8],
        vec![false, true, true, false, false, false, true, false],
    ];
    let mut samples = [Sample::default(); 8];
    samples[0] = Sample {
        count: 100,
        utility: 100,
    };
    samples[2] = Sample {
        count: 7,
        utility: 7,
    };
    samples[1] = Sample {
        count: 9,
        utility: 0,
    };
    assert_eq!(exits(&tables, &[1, 3], &samples), [1; 8]);
    samples[2].count = 8;
    samples[2].utility = 8;
    assert_eq!(exits(&tables, &[1, 3], &samples), [0, 1, 0, 1, 0, 1, 0, 1]);
    samples[1].utility = -3;
    assert_eq!(exits(&tables, &[1, 3], &samples), [0, 1, 0, 1, 0, 1, 0, 1]);
}

#[test]
fn earlier_step_competes_against_the_updated_continuation() {
    // Only the middle step separates the two groups. Always releasing
    // beats always holding, but loses to the calibrated continuation.
    let tables = [vec![false; 2], vec![false, true], vec![true; 2]];
    let samples = [
        Sample {
            count: 12,
            utility: 12,
        },
        Sample {
            count: 8,
            utility: -1,
        },
    ];
    assert_eq!(exits(&tables, &[0, 1, 1], &samples), [1, 2]);
}

#[test]
fn ten_questions_fit_the_path_mask_and_large_weights_are_exact() {
    let labels: Vec<_> = (0usize..1024)
        .map(|row| row.count_ones() % 2 == 1)
        .collect();
    let plan = Plan::build(&labels, &[u64::MAX; 1024]);
    for (row, &answer) in labels.iter().enumerate() {
        let mut next = 0;
        let actual = plan.run(|bit| {
            assert_eq!(bit, next);
            next += 1;
            row & (1 << bit) != 0
        });
        assert_eq!(actual, (answer, 1023, row as u16));
    }
}
