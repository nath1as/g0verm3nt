//! A one-line summary of a sample.

use crate::stats::{mean, median};

pub fn summary(values: &[f64]) -> String {
    match (mean(values), median(values)) {
        (Some(a), Some(m)) => format!("n={} mean={:.2} median={:.2}", values.len(), a, m),
        _ => "n=0".to_string(),
    }
}
