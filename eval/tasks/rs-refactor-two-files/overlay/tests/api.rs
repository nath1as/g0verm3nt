use stats_demo::report::summary;
use stats_demo::{mean, median};

#[test]
fn mean_and_median() {
    assert_eq!(mean(&[1.0, 2.0, 3.0, 6.0]), Some(3.0));
    assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
    assert_eq!(median(&[1.0, 2.0, 3.0, 4.0]), Some(2.5));
    assert_eq!(mean(&[]), None);
}

#[test]
fn summary_line() {
    assert_eq!(summary(&[1.0, 2.0, 3.0, 6.0]), "n=4 mean=3.00 median=2.50");
    assert_eq!(summary(&[]), "n=0");
}
