use percent_demo::{clamp_percent, percent_of};

#[test]
fn exact_values() {
    assert_eq!(percent_of(1, 4), 25);
    assert_eq!(percent_of(0, 9), 0);
    assert_eq!(percent_of(9, 9), 100);
}

#[test]
fn rounds_to_nearest() {
    assert_eq!(percent_of(1, 3), 33);
    assert_eq!(percent_of(2, 3), 67);
    assert_eq!(percent_of(1, 8), 13);
}

#[test]
fn empty_total() {
    assert_eq!(percent_of(5, 0), 0);
}

#[test]
fn clamps() {
    assert_eq!(clamp_percent(-5), 0);
    assert_eq!(clamp_percent(250), 100);
    assert_eq!(clamp_percent(42), 42);
}
