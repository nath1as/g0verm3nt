//! Small dual ridge fit for sparse token logit edits.
//!
//! The returned `A` has `rank` rows. Each sparse row in the second result is
//! one token's coefficients in `B`, so `B[token] * A * x` is its logit delta.

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn cholesky_solve(mut a: Vec<Vec<f64>>, mut b: Vec<f64>) -> Result<Vec<f64>, String> {
    let n = b.len();
    for i in 0..n {
        for j in 0..=i {
            let v = a[i][j] - dot(&a[i][..j], &a[j][..j]);
            if i == j {
                if !v.is_finite() || v <= 0.0 {
                    return Err("ridge system is not positive definite".into());
                }
                a[i][j] = v.sqrt();
            } else {
                a[i][j] = v / a[j][j];
            }
        }
    }
    for i in 0..n {
        b[i] = (b[i] - dot(&a[i][..i], &b[..i])) / a[i][i];
    }
    for i in (0..n).rev() {
        let s = (i + 1..n).map(|j| a[j][i] * b[j]).sum::<f64>();
        b[i] = (b[i] - s) / a[i][i];
    }
    Ok(b)
}

type Factors = (Vec<Vec<f32>>, Vec<(usize, Vec<f32>)>);

/// Constrain the edit to the orthogonal complement of control states.
/// For any resulting row w, w·h = w·project(h), so fitting the projected
/// inputs preserves the targets while keeping the control logits unchanged.
pub fn project(hidden: &mut [Vec<f32>], controls: &[Vec<f32>]) -> Result<(), String> {
    let width = hidden.first().ok_or("no training states")?.len();
    let mut basis: Vec<Vec<f64>> = Vec::new();
    let residual = |v: &[f32], basis: &[Vec<f64>]| -> Result<Vec<f64>, String> {
        if v.len() != width || !v.iter().all(|x| x.is_finite()) {
            return Err("invalid control state".into());
        }
        let mut r: Vec<_> = v.iter().map(|&a| a as f64).collect();
        for direction in basis {
            let d = dot(direction, &r);
            for (x, y) in r.iter_mut().zip(direction) {
                *x -= d * y;
            }
        }
        Ok(r)
    };
    for v in controls {
        let r = residual(v, &basis)?;
        let scale = dot(&r, &r).sqrt();
        if scale > 1e-8 {
            basis.push(r.into_iter().map(|x| x / scale).collect());
        }
    }
    for row in hidden {
        let r = residual(row, &basis)?;
        if dot(&r, &r) < 1e-12 {
            return Err("training state already protected".into());
        }
        *row = r.into_iter().map(|x| x as f32).collect();
    }
    Ok(())
}

/// Fit `boost` at every raw hidden state, returning `A` and sparse token rows `B`.
pub fn fit(hidden: &[Vec<f32>], targets: &[usize], boost: f32) -> Result<Factors, String> {
    let n = hidden.len();
    if n == 0 || targets.len() != n || !boost.is_finite() || boost <= 0.0 {
        return Err("invalid lessons or boost".into());
    }
    let d = hidden[0].len();
    if d == 0
        || hidden
            .iter()
            .any(|x| x.len() != d || x.iter().any(|v| !v.is_finite()))
    {
        return Err("invalid hidden dimensions or values".into());
    }
    if n > 64 {
        return Err("too many fit examples".into());
    }
    let mut scales = Vec::with_capacity(n);
    let mut x = Vec::with_capacity(n);
    for row in hidden {
        let norm = row
            .iter()
            .map(|&z| (z as f64) * (z as f64))
            .sum::<f64>()
            .sqrt();
        if !norm.is_finite() || norm <= 1e-20 {
            return Err("zero or invalid hidden vector".into());
        }
        scales.push(norm);
        x.push(row.iter().map(|&z| z as f64 / norm).collect::<Vec<_>>());
    }
    let mut gram = vec![vec![0.0; n]; n];
    for i in 0..n {
        for j in 0..=i {
            gram[i][j] = dot(&x[i], &x[j]);
            gram[j][i] = gram[i][j];
        }
    }
    let ridge = 1e-6;
    for (i, row) in gram.iter_mut().enumerate() {
        row[i] += ridge;
    }
    let mut tokens = targets.to_vec();
    tokens.sort_unstable();
    tokens.dedup();
    let mut coeff = vec![vec![0.0; n]; tokens.len()];
    for (ti, &token) in tokens.iter().enumerate() {
        let rhs = (0..n)
            .map(|i| {
                if targets[i] == token {
                    boost as f64 / scales[i]
                } else {
                    0.0
                }
            })
            .collect();
        coeff[ti] = cholesky_solve(gram.clone(), rhs)?;
    }
    // Each training position is already a low-rank factor. Keep every
    // direction, and check off-target interference after conversion to f32.
    let f32_rows = |rows: Vec<Vec<f64>>| {
        rows.into_iter()
            .map(|row| row.into_iter().map(|v| v as f32).collect::<Vec<_>>())
            .collect::<Vec<_>>()
    };
    let a = f32_rows(x);
    let b = f32_rows(coeff);
    for (row, &expected) in hidden.iter().zip(targets) {
        let projected = a
            .iter()
            .map(|direction| direction.iter().zip(row).map(|(x, y)| x * y).sum::<f32>())
            .collect::<Vec<_>>();
        for (&token, weights) in tokens.iter().zip(&b) {
            let want = if token == expected { boost } else { 0.0 };
            let got = weights
                .iter()
                .zip(&projected)
                .map(|(x, y)| x * y)
                .sum::<f32>();
            if !got.is_finite() || (got - want).abs() > boost * 0.02 {
                return Err("poor fit: requested token logits interfere".into());
            }
        }
    }
    Ok((a, tokens.into_iter().zip(b).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn predict(a: &[Vec<f32>], b: &[(usize, Vec<f32>)], t: usize, x: &[f32]) -> f32 {
        let v = b.iter().find(|r| r.0 == t).unwrap();
        v.1.iter()
            .zip(a)
            .map(|(w, row)| w * row.iter().zip(x).map(|(p, q)| p * q).sum::<f32>())
            .sum()
    }
    #[test]
    fn protected_directions_receive_no_update() {
        let mut x = vec![vec![2., 3., 1.]];
        let controls = vec![vec![1., 1., 0.], vec![0., 1., 1.]];
        let raw = x[0].clone();
        assert!(project(&mut x, &controls).is_err());
        let mut x = vec![vec![3., 3., 1.]];
        let input = x[0].clone();
        project(&mut x, &controls).unwrap();
        let (a, b) = fit(&x, &[1], 5.).unwrap();
        assert!((predict(&a, &b, 1, &input) - 5.).abs() < 1e-4);
        for row in controls.iter().chain([&raw]) {
            assert!(predict(&a, &b, 1, row).abs() < 1e-4);
        }
    }
    #[test]
    fn repeated_token_and_scaled_features() {
        let h = vec![vec![2., 0.], vec![0., 3.], vec![0., 3.]];
        let (a, b) = fit(&h, &[7, 8, 8], 5.).unwrap();
        assert!((predict(&a, &b, 7, &h[0]) - 5.).abs() < 0.02);
        assert!((predict(&a, &b, 8, &h[1]) - 5.).abs() < 0.02);
        assert!((predict(&a, &b, 8, &h[2]) - 5.).abs() < 0.02);
    }
    #[test]
    fn interference_is_rejected() {
        assert!(fit(&[vec![1., 0.], vec![1., 0.]], &[1, 2], 3.).is_err());
        assert!(fit(&[vec![1., 0.], vec![0., 1.]], &[1, 1], 3.).is_ok());
    }
    #[test]
    fn poor_rank_limited_fit_is_rejected() {
        // Orthogonal examples with distinct targets remain exactly representable.
        let mut h = Vec::new();
        let mut t = Vec::new();
        for i in 0..66 {
            let mut r = vec![0.; 66];
            r[i] = 1.;
            h.push(r);
            t.push(i);
        }
        let result = fit(&h, &t, 2.);
        assert!(result.is_err());
    }
}
