// The helpers live in their own module; the crate root re-exports them.
use stats_demo::stats::{mean, median};

#[test]
fn module_path_exists() {
    assert_eq!(mean(&[2.0, 4.0]), Some(3.0));
    assert_eq!(median(&[5.0]), Some(5.0));
}
