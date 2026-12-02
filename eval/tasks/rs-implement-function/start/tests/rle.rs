use rle_demo::{rle_decode, rle_encode};

#[test]
fn encodes_runs() {
    assert_eq!(rle_encode("aaabcc"), "3a1b2c");
    assert_eq!(rle_encode(""), "");
}

#[test]
fn decodes_runs() {
    assert_eq!(rle_decode("3a1b2c").as_deref(), Some("aaabcc"));
}
