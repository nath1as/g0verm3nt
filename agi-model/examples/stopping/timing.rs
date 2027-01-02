//! Optional warm prediction timings. No measurements enter selection.
use super::*;
use agi_model::{Audit, RecursiveInvention};
use std::hint::black_box;
use std::time::{Duration, Instant};

pub(super) fn measure(
    memory: &Reflection,
    training: &[Audit],
    validation: &[Audit],
    programs: &[Stopping; 2],
) -> String {
    let mut out = String::new();
    for (p, width) in programs.iter().zip([1, 8]) {
        let mut uniform = RecursiveInvention::fit(memory, training, validation, 4, width).unwrap();
        uniform.optimize().unwrap();
        let mut samples = [Vec::new(), Vec::new(), Vec::new()];
        for seed in 1001..=1009 {
            let mut elapsed = [Duration::ZERO; 3];
            let mut count = 0;
            let mut monitor = Reliability::new(memory);
            for (table, order, n) in streams::stream(seed, streams::Middle::Random) {
                let model = setup(5, table, &order, n);
                let menu = audits::candidates(memory, &model, &order[n..]);
                if menu.is_empty() {
                    continue;
                }
                let predict = |i: usize, x: u64| {
                    match i {
                        0 => p.program().predict(&monitor, &model, x),
                        1 => uniform.predict(&monitor, &model, x),
                        _ => p.predict(StopMode::Final, &monitor, &model, x),
                    }
                    .unwrap()
                };
                for &x in &menu {
                    let expected = predict(0, x);
                    assert_eq!(predict(1, x), expected);
                    assert_eq!(predict(2, x), expected);
                }
                // Rotate which implementation goes first on this same snapshot.
                for round in 0..3 {
                    for j in 0..3 {
                        let i = (round + j) % 3;
                        let start = Instant::now();
                        for _ in 0..8 {
                            for &x in &menu {
                                black_box(predict(i, black_box(x)));
                            }
                        }
                        elapsed[i] += start.elapsed();
                    }
                }
                count += 24 * menu.len();
                audits::check(&mut monitor, &model, &menu, table);
            }
            for (times, total) in samples.iter_mut().zip(elapsed) {
                times.push(total.as_nanos() / count as u128);
            }
        }
        for (name, mut times) in ["eager", "uniform", "weighted"].into_iter().zip(samples) {
            times.sort_unstable();
            writeln!(
                out,
                "width={width} {name} ns/prediction median={} sorted={times:?}",
                times[4]
            )
            .unwrap();
        }
    }
    out
}
