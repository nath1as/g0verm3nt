//! Exhaustive follow-up to the sampled related family. No random generator.
use agi_model::synthesis::{Access, Event, Mind};
use std::collections::BTreeSet;

// Every function depending on both slots. Excludes constants, projections
// and negated projections. Distinct slots may use the very same operation.
const OPS: [u8; 10] = [1, 2, 4, 6, 7, 8, 9, 11, 13, 14];

fn combine(op: u8, a: u16, b: u16) -> u16 {
    let mut table = 0;
    for (i, region) in [!a & !b, a & !b, !a & b, a & b].into_iter().enumerate() {
        if op & (1 << i) != 0 {
            table |= region;
        }
    }
    table
}
fn answer(table: u16, x: u64) -> bool {
    table & (1 << x) != 0
}

fn run() -> String {
    let fields = [0xaaaa, 0xcccc, 0xf0f0, 0xff00];
    let mut distinct = BTreeSet::new();
    let mut exact = [0; 3];
    let mut wrong = [0; 3];
    let mut open = [0; 3];
    let mut informed = 0;
    let mut tasks = 0;
    let mut first_miss = None;
    for i in 0..4 {
        for j in i + 1..4 {
            let rest: Vec<_> = (0..4).filter(|&b| b != i && b != j).collect();
            for a in OPS {
                for b in OPS {
                    let left = combine(a, fields[i], fields[j]);
                    let right = combine(b, fields[rest[0]], fields[rest[1]]);
                    let mut m = Mind::default();
                    for (id, source) in [(0, left), (1, right)] {
                        m.apply(Event::Begin { id, budget: 16 }).unwrap();
                        while let Some(q) = m.status().unwrap().next {
                            m.apply(Event::Answer {
                                input: q.input,
                                value: answer(source, q.input),
                                revision: m.revision(),
                            })
                            .unwrap();
                        }
                    }
                    for op in OPS {
                        let target = combine(op, left, right);
                        tasks += 1;
                        distinct.insert(target);
                        // Stronger prior, given that exactly the two taught
                        // predicates suffice. Read once per joint reply.
                        let project = |x| {
                            m.definitions()
                                .iter()
                                .enumerate()
                                .fold(0usize, |key, (bit, d)| {
                                    key | (usize::from(d.concept().eval(x).unwrap()) << bit)
                                })
                        };
                        let mut local = [None; 4];
                        for x in 0..16 {
                            local[project(x)].get_or_insert_with(|| answer(target, x));
                        }
                        assert!(local.iter().all(Option::is_some));
                        informed += usize::from(
                            (0..16).all(|x| local[project(x)] == Some(answer(target, x))),
                        );
                        let mut q = m.trial(Access::Full, 8).unwrap();
                        for _ in 0..8 {
                            let x = q.ask().unwrap().unwrap().input;
                            q.observe(x, answer(target, x)).unwrap();
                        }
                        let mut complete = [true; 3];
                        for (x, f) in q.assess().unwrap().forecasts.into_iter().enumerate() {
                            if f.observed.is_some() {
                                continue;
                            }
                            let y = answer(target, x as u64);
                            for (k, v) in [f.best(), f.conditional, f.anticipated]
                                .into_iter()
                                .enumerate()
                            {
                                complete[k] &= v == Some(y);
                                wrong[k] += usize::from(v == Some(!y));
                                open[k] += usize::from(v.is_none());
                            }
                        }
                        if !complete[0] && first_miss.is_none() {
                            first_miss = Some((left, right, target));
                        }
                        for (count, ok) in exact.iter_mut().zip(complete) {
                            *count += usize::from(ok);
                        }
                    }
                }
            }
        }
    }
    assert_eq!(tasks, 6000);
    assert_eq!(wrong[1], 0, "target must be expressible in this family");
    format!("tasks={tasks} distinct={} checks=8\ninformed_pair_exact={informed} checks=4\n[combined, conditional, classifier]\nexact={exact:?} wrong_rows={wrong:?} open_rows={open:?}\nfirst_combined_miss (left, right, target)={first_miss:?}\n",distinct.len())
}
fn main() {
    print!("{}", run());
}
#[test]
fn replay() {
    assert_eq!(run(), include_str!("../studies/synthesis_cube.txt"));
}
