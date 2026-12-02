use rle_demo::{rle_decode, rle_encode};

#[test]
fn encodes_runs() {
    assert_eq!(rle_encode("aaabcc"), "3a1b2c");
    assert_eq!(rle_encode(""), "");
    assert_eq!(rle_encode("zzzzzzzzzzzz"), "12z");
}

#[test]
fn decodes_runs() {
    assert_eq!(rle_decode("3a1b2c").as_deref(), Some("aaabcc"));
    assert_eq!(rle_decode("12z").as_deref(), Some("zzzzzzzzzzzz"));
    assert_eq!(rle_decode("").as_deref(), Some(""));
}

#[test]
fn rejects_malformed() {
    for bad in ["a", "3", "0a", "3a4", "ab"] {
        assert_eq!(rle_decode(bad), None, "{bad}");
    }
}

#[test]
fn round_trips() {
    for s in ["", "a", "aab", "hello world", "mississippi", "ééé→→"] {
        assert_eq!(rle_decode(&rle_encode(s)).as_deref(), Some(s));
    }
}
