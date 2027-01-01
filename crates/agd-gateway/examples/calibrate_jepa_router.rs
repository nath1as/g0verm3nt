//! Offline `Code-JEPA` router calibrator driven strictly by public `eval/results/*.json` traces.
//! Never reads customer traffic or writes customer data.

use std::path::PathBuf;

use agd_runtime::jepa_planner::{CodeJepaWorldModel, calibrate_from_eval_result_json};

fn main() {
    let eval = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../eval");
    let results_dir = eval.join("results");
    let out_path = eval.join("jepa_router_calibrated.json");

    let mut files: Vec<PathBuf> = std::fs::read_dir(&results_dir)
        .expect("read eval/results")
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    files.sort();
    let newest = files.last().expect("at least one eval/results/*.json");
    let raw = std::fs::read_to_string(newest).expect("read newest eval json");

    let (model, transitions) =
        calibrate_from_eval_result_json(&raw).expect("calibrate from eval json");
    model.save_json(&out_path).expect("save calibrated model");
    let size = std::fs::metadata(&out_path).expect("stat output").len();
    let _reloaded = CodeJepaWorldModel::load_or_default(&out_path);
    println!(
        "calibrated_jepa_router: source={} transitions={transitions} out={} bytes={size}",
        newest.display(),
        out_path.display()
    );
    assert!(size < 100 * 1024, "expected checkpoint < 100 KB, got {size}");
}
