//! Smallest proof: drive Needle 3 through the cactus.h C ABI (engine 4.2.2, linux-x86_64).
use serde_json::{json, Value};
use std::ffi::{c_char, c_float, c_int, c_uchar, c_ulonglong, CStr, CString};
use std::time::Instant;

extern "C" {
    fn cactus_load(cact: *const c_uchar, n: c_ulonglong) -> c_int;
    fn cactus_last_error() -> *const c_char;
    fn cactus_init(system: *const c_char, tools: *const c_char, index: *const c_char) -> c_int;
    fn cactus_complete(input: *const c_char, pcm: *const c_float, samples: c_int, max_new: c_int, out: *mut c_char, cap: c_int) -> c_int;
    fn cactus_reset();
    fn cactus_embed(input: *const c_char, pcm: *const c_float, samples: c_int, out: *mut c_float, cap: c_int) -> c_int;
}

fn err() -> String {
    unsafe { CStr::from_ptr(cactus_last_error()).to_string_lossy().into_owned() }
}
fn cs(s: &str) -> CString { CString::new(s).unwrap() }

fn init(tools: &Value, system: &str) {
    let rc = unsafe { cactus_init(cs(system).as_ptr(), cs(&tools.to_string()).as_ptr(), std::ptr::null()) };
    assert!(rc >= 0, "init: {}", err());
}
fn complete(text: &str) -> Value {
    let mut buf = vec![0u8; 65536];
    unsafe { cactus_reset() };
    let rc = unsafe { cactus_complete(cs(text).as_ptr(), std::ptr::null(), 0, 256, buf.as_mut_ptr() as *mut c_char, buf.len() as c_int) };
    assert!(rc >= 0, "complete: {}", err());
    let s = unsafe { CStr::from_ptr(buf.as_ptr() as *const c_char) }.to_string_lossy().into_owned();
    serde_json::from_str(&s).unwrap_or_else(|e| json!({"unparseable": s, "err": e.to_string()}))
}
fn embed(text: &str) -> Vec<f32> {
    let dim = unsafe { cactus_embed(cs(text).as_ptr(), std::ptr::null(), 0, std::ptr::null_mut(), 0) };
    assert!(dim > 0, "embed dim: {}", err());
    let mut v = vec![0f32; dim as usize];
    let rc = unsafe { cactus_embed(cs(text).as_ptr(), std::ptr::null(), 0, v.as_mut_ptr(), dim) };
    assert_eq!(rc, dim, "embed: {}", err());
    v
}
fn rss_kb(key: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status").unwrap().lines()
        .find(|l| l.starts_with(key)).and_then(|l| l.split_whitespace().nth(1)).and_then(|n| n.parse().ok()).unwrap_or(0)
}
fn median_ms(mut v: Vec<f64>) -> f64 { v.sort_by(|a, b| a.partial_cmp(b).unwrap()); (v[9] + v[10]) / 2.0 }

fn main() {
    let path = std::env::args().nth(1).expect("usage: needle-proof <needle3.cact>");
    let data = std::fs::read(&path).unwrap();
    let t = Instant::now();
    assert!(unsafe { cactus_load(data.as_ptr(), data.len() as u64) } >= 0, "load: {}", err());
    let load_ms = t.elapsed().as_secs_f64() * 1e3;
    println!("cold load (read excluded): {load_ms:.1} ms; RSS {} MB", rss_kb("VmRSS:") / 1024);

    // (a) function selection among four made-up functions
    let tools = json!([
      {"name":"book_table","description":"Reserve a restaurant table.","parameters":{"type":"object","properties":{"restaurant":{"type":"string"},"party_size":{"type":"integer"},"time":{"type":"string","description":"time of day"}},"required":["restaurant","party_size"]}},
      {"name":"set_thermostat","description":"Set the home temperature.","parameters":{"type":"object","properties":{"celsius":{"type":"number"},"room":{"type":"string"}},"required":["celsius"]}},
      {"name":"send_message","description":"Send a text message to a contact.","parameters":{"type":"object","properties":{"to":{"type":"string"},"body":{"type":"string"}},"required":["to","body"]}},
      {"name":"play_music","description":"Play a song or artist.","parameters":{"type":"object","properties":{"query":{"type":"string"}},"required":["query"]}}]);
    init(&tools, "");
    let sentences = ["Table for four at Luigi's at 8pm please", "Make the bedroom 21 degrees", "Tell Anna I'll be ten minutes late", "Put on some Miles Davis", "What is the capital of Peru?"];
    let mut lat = vec![];
    for s in sentences {
        let t = Instant::now();
        let r = complete(s);
        lat.push(t.elapsed().as_secs_f64() * 1e3);
        println!("(a) {s:?} -> calls={} suppressed={} conf={}", r["function_calls"], r["suppressed_calls"], r["confidence"]);
    }
    // 20 timed calls on the same sentences cycled
    let mut l20 = vec![];
    for i in 0..20 { let t = Instant::now(); let _ = complete(sentences[i % 5]); l20.push(t.elapsed().as_secs_f64() * 1e3); }
    println!("(a) median latency of 20 calls: {:.1} ms", median_ms(l20));

    // (b) extraction into a schema
    let schema = json!([{"name":"contact_card","description":"Extract contact details from text.","parameters":{"type":"object","properties":{"name":{"type":"string"},"email":{"type":"string"},"phone":{"type":"string"}},"required":["name"]}}]);
    init(&schema, "");
    let msg = "hey so ya can reach dr. Okafor-Smythe thru okafor.s@example.org or if its urgent just ring +44 20 7946 0958, ok?";
    let r = complete(msg);
    println!("(b) extraction -> {} (conf {})", r["function_calls"], r["confidence"]);
    let mut l20 = vec![];
    for _ in 0..20 { let t = Instant::now(); let _ = complete(msg); l20.push(t.elapsed().as_secs_f64() * 1e3); }
    println!("(b) median latency of 20 calls: {:.1} ms", median_ms(l20));

    // (c) embeddings
    let texts = ["fix the failing unit test", "repair a broken test case", "book a flight to Rome", "reserve plane tickets to Italy", "the cat sat on the mat", "a feline rested on the rug"];
    let vs: Vec<Vec<f32>> = texts.iter().map(|t| embed(t)).collect();
    println!("(c) embedding dim {}", vs[0].len());
    let cos = |a: &[f32], b: &[f32]| { let d: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum(); let n = |v: &[f32]| v.iter().map(|x| x * x).sum::<f32>().sqrt(); d / (n(a) * n(b)) };
    for (i, a) in vs.iter().enumerate() {
        let row: Vec<String> = vs.iter().map(|b| format!("{:5.2}", cos(a, b))).collect();
        println!("   {} {:<34}", row.join(" "), texts[i]);
    }
    let mut l20 = vec![];
    for i in 0..20 { let t = Instant::now(); let _ = embed(texts[i % 6]); l20.push(t.elapsed().as_secs_f64() * 1e3); }
    println!("(c) median latency of 20 embeds: {:.1} ms", median_ms(l20));
    println!("peak RSS (VmHWM) {} MB, final RSS {} MB", rss_kb("VmHWM:") / 1024, rss_kb("VmRSS:") / 1024);
}
