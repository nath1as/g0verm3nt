//! Runs `golem/tools/check_golem_deps.sh` so the dependency gate is part of `cargo test`.

use std::path::Path;
use std::process::Command;

#[test]
fn golem_has_no_server_side_dependencies() {
    let golem_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = Command::new("bash")
        .arg(golem_dir.join("tools/check_golem_deps.sh"))
        .output()
        .expect("run check_golem_deps.sh");
    assert!(
        out.status.success(),
        "dependency gate failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
