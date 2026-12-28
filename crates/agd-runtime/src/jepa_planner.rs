//! Pure-Rust CPU Code-JEPA World Model and action-conditioned CEGAR repair planner.
//!
//! Ported from `aessence-gpu::code_jepa` without any GPU/CUDA or external dependencies:
//! - **VICReg** anti-collapse regularization (`VicRegConfig`, `vicreg_loss_and_grad`)
//! - **I-JEPA** EMA stop-gradient target encoder (`LatentEncoder::ema_update`)
//! - **V-JEPA** Violation-of-Expectation (VoE) surprise scoring (`CodeJepaWorldModel::voe_score`)
//! - **V-JEPA 2-AC** Action-conditioned latent planner (`CodeJepaWorldModel::rank_actions_to_goal`)

use serde::{Deserialize, Serialize};
use std::path::Path;

/// Hyperparameters for VICReg anti-collapse regularization.
#[derive(Clone, Debug)]
pub struct VicRegConfig {
    pub inv_weight: f32,
    pub var_weight: f32,
    pub cov_weight: f32,
    pub gamma: f32,
    pub eps: f32,
}

impl Default for VicRegConfig {
    fn default() -> Self {
        Self {
            inv_weight: 25.0,
            var_weight: 25.0,
            cov_weight: 1.0,
            gamma: 1.0,
            eps: 1e-4,
        }
    }
}

/// Scalar loss terms and embedding health statistics from VICReg evaluation.
#[derive(Clone, Debug, Default)]
pub struct VicRegBreakdown {
    pub invariance: f32,
    pub variance: f32,
    pub covariance: f32,
    pub total: f32,
    pub min_dim_std: f32,
    pub offdiag_cov_rms: f32,
}

/// Computes `(min_dim_std, offdiag_cov_rms)` for a row-major `[batch, dim]` embedding matrix.
pub fn compute_stats(z: &[f32], batch: usize, dim: usize, eps: f32) -> (f32, f32) {
    if batch == 0 || dim == 0 {
        return (0.0, 0.0);
    }
    assert_eq!(z.len(), batch * dim, "z length must equal batch * dim");

    let inv_b = 1.0 / (batch as f32);
    let denom = ((batch.saturating_sub(1)).max(1)) as f32;

    let mut means = vec![0.0f32; dim];
    for row in z.chunks_exact(dim) {
        for (m, &val) in means.iter_mut().zip(row) {
            *m += val;
        }
    }
    for m in &mut means {
        *m *= inv_b;
    }

    let mut centered = vec![0.0f32; batch * dim];
    let mut min_dim_std = f32::INFINITY;
    for j in 0..dim {
        let mut var_sum = 0.0f32;
        for b in 0..batch {
            let c = z[b * dim + j] - means[j];
            centered[b * dim + j] = c;
            var_sum += c * c;
        }
        let std_j = (var_sum / denom + eps).sqrt();
        if std_j < min_dim_std {
            min_dim_std = std_j;
        }
    }
    if !min_dim_std.is_finite() {
        min_dim_std = 0.0;
    }

    if dim <= 1 {
        return (min_dim_std, 0.0);
    }

    let mut offdiag_sq_sum = 0.0f32;
    for i in 0..dim {
        for j in (i + 1)..dim {
            let mut cov_ij = 0.0f32;
            for b in 0..batch {
                cov_ij += centered[b * dim + i] * centered[b * dim + j];
            }
            cov_ij /= denom;
            offdiag_sq_sum += 2.0 * cov_ij * cov_ij;
        }
    }
    let offdiag_cov_rms = (offdiag_sq_sum / ((dim * (dim - 1)) as f32)).sqrt();
    (min_dim_std, offdiag_cov_rms)
}

/// Computes VICReg loss breakdown and exact analytical gradient `dL/dz_pred` (treating `z_target`
/// as a stop-gradient EMA target).
pub fn vicreg_loss_and_grad(
    z_pred: &[f32],
    z_target: &[f32],
    batch: usize,
    dim: usize,
    cfg: &VicRegConfig,
) -> (VicRegBreakdown, Vec<f32>) {
    if batch == 0 || dim == 0 {
        return (VicRegBreakdown::default(), Vec::new());
    }
    assert_eq!(
        z_pred.len(),
        batch * dim,
        "z_pred length must equal batch * dim"
    );
    assert_eq!(
        z_target.len(),
        batch * dim,
        "z_target length must equal batch * dim"
    );

    let bd_inv = (batch * dim) as f32;
    let inv_b = 1.0 / (batch as f32);
    let inv_dim = 1.0 / (dim as f32);
    let denom = ((batch.saturating_sub(1)).max(1)) as f32;

    // 1. Invariance: mean((z_pred - z_target)^2)
    let mut grad = vec![0.0f32; batch * dim];
    let mut inv_sum = 0.0f32;
    let inv_grad_scale = cfg.inv_weight * (2.0 / bd_inv);
    for ((&zp, &zt), g) in z_pred.iter().zip(z_target).zip(&mut grad) {
        let diff = zp - zt;
        inv_sum += diff * diff;
        *g += inv_grad_scale * diff;
    }
    let invariance = inv_sum / bd_inv;

    // Center z_pred across the batch for variance and covariance terms.
    let mut means = vec![0.0f32; dim];
    for row in z_pred.chunks_exact(dim) {
        for (m, &val) in means.iter_mut().zip(row) {
            *m += val;
        }
    }
    for m in &mut means {
        *m *= inv_b;
    }

    let mut centered = vec![0.0f32; batch * dim];
    let mut min_dim_std = f32::INFINITY;
    let mut var_hinge_sum = 0.0f32;

    // 2. Variance hinge: mean_j max(0, gamma - sqrt(var_j + eps))
    for (j, &mean_j) in means.iter().enumerate() {
        let mut var_sum = 0.0f32;
        for b in 0..batch {
            let c = z_pred[b * dim + j] - mean_j;
            centered[b * dim + j] = c;
            var_sum += c * c;
        }
        let std_j = (var_sum / denom + cfg.eps).sqrt();
        if std_j < min_dim_std {
            min_dim_std = std_j;
        }
        let hinge = cfg.gamma - std_j;
        if hinge > 0.0 {
            var_hinge_sum += hinge;
            let scale = -cfg.var_weight * inv_dim / (denom * std_j);
            for b in 0..batch {
                grad[b * dim + j] += scale * centered[b * dim + j];
            }
        }
    }
    if !min_dim_std.is_finite() {
        min_dim_std = 0.0;
    }
    let variance = var_hinge_sum * inv_dim;

    // 3. Off-diagonal covariance Frobenius penalty: sum_{i != j} C_{ij}^2 / dim
    let mut cov_mat = vec![0.0f32; dim * dim];
    let mut offdiag_sq_sum = 0.0f32;
    for i in 0..dim {
        for j in (i + 1)..dim {
            let mut c_ij = 0.0f32;
            for b in 0..batch {
                c_ij += centered[b * dim + i] * centered[b * dim + j];
            }
            c_ij /= denom;
            cov_mat[i * dim + j] = c_ij;
            cov_mat[j * dim + i] = c_ij;
            offdiag_sq_sum += 2.0 * c_ij * c_ij;
        }
    }
    let covariance = offdiag_sq_sum * inv_dim;
    let offdiag_cov_rms = if dim > 1 {
        (offdiag_sq_sum / ((dim * (dim - 1)) as f32)).sqrt()
    } else {
        0.0
    };

    // dL_cov / dz_pred[b, k] = (4 / (dim * denom)) * sum_{j != k} C_{kj} * z_c[b, j]
    if dim > 1 && cfg.cov_weight != 0.0 {
        let cov_scale = cfg.cov_weight * 4.0 * inv_dim / denom;
        for (c_row, g_row) in centered.chunks_exact(dim).zip(grad.chunks_exact_mut(dim)) {
            for (k, gk) in g_row.iter_mut().enumerate() {
                let mat_row = &cov_mat[k * dim..(k + 1) * dim];
                let acc: f32 = mat_row.iter().zip(c_row).map(|(&m, &c)| m * c).sum();
                *gk += cov_scale * acc;
            }
        }
    }

    let total =
        cfg.inv_weight * invariance + cfg.var_weight * variance + cfg.cov_weight * covariance;
    let breakdown = VicRegBreakdown {
        invariance,
        variance,
        covariance,
        total,
        min_dim_std,
        offdiag_cov_rms,
    };
    (breakdown, grad)
}

/// Deterministic SplitMix64 PRNG for pure-Rust Xavier initialization.
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self {
            state: seed.wrapping_add(0x9E37_79B9_7F4A_7C15),
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform float in `[-1.0, 1.0]`.
    fn next_signed_f32(&mut self) -> f32 {
        let bits = (self.next_u64() >> 40) as u32;
        let u = (bits as f32) / ((1u32 << 24) as f32);
        2.0 * u - 1.0
    }
}

/// Deterministic 2-layer MLP encoder (`d_in -> d_hid -> d_lat`, ReLU hidden activation)
/// supporting I-JEPA exponential moving average (EMA) target updates.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LatentEncoder {
    pub d_in: usize,
    pub d_hid: usize,
    pub d_lat: usize,
    pub w1: Vec<f32>,
    pub b1: Vec<f32>,
    pub w2: Vec<f32>,
    pub b2: Vec<f32>,
}

impl LatentEncoder {
    /// Initializes a 2-layer MLP (`d_in -> d_hid -> d_lat`) with deterministic Xavier-uniform weights.
    pub fn new(d_in: usize, d_hid: usize, d_lat: usize, seed: u64) -> Self {
        let mut rng = SplitMix64::new(seed);
        let scale1 = (6.0 / ((d_in + d_hid).max(1) as f32)).sqrt();
        let scale2 = (6.0 / ((d_hid + d_lat).max(1) as f32)).sqrt();

        let w1 = (0..d_hid * d_in)
            .map(|_| rng.next_signed_f32() * scale1)
            .collect();
        let b1 = vec![0.0f32; d_hid];
        let w2 = (0..d_lat * d_hid)
            .map(|_| rng.next_signed_f32() * scale2)
            .collect();
        let b2 = vec![0.0f32; d_lat];

        Self {
            d_in,
            d_hid,
            d_lat,
            w1,
            b1,
            w2,
            b2,
        }
    }

    /// Forward pass returning `(hidden_pre_relu, hidden_post_relu, output)`.
    fn forward_cached(&self, x: &[f32]) -> (Vec<f32>, Vec<f32>, Vec<f32>) {
        assert_eq!(x.len(), self.d_in, "input length must equal d_in");
        let mut z1 = vec![0.0f32; self.d_hid];
        let mut h1 = vec![0.0f32; self.d_hid];
        for i in 0..self.d_hid {
            let row = &self.w1[i * self.d_in..(i + 1) * self.d_in];
            let sum = self.b1[i] + row.iter().zip(x).map(|(&w, &xj)| w * xj).sum::<f32>();
            z1[i] = sum;
            h1[i] = sum.max(0.0);
        }

        let mut out = vec![0.0f32; self.d_lat];
        for (k, out_k) in out.iter_mut().enumerate() {
            let row = &self.w2[k * self.d_hid..(k + 1) * self.d_hid];
            *out_k = self.b2[k] + row.iter().zip(&h1).map(|(&w, &hi)| w * hi).sum::<f32>();
        }
        (z1, h1, out)
    }

    /// Encodes an input feature vector of length `d_in` into a latent vector of length `d_lat`.
    pub fn encode(&self, x: &[f32]) -> Vec<f32> {
        self.forward_cached(x).2
    }

    /// Accumulates parameter gradients given `d_out` and returns input gradient `d_x`.
    fn backward_accum(
        &self,
        x: &[f32],
        z1: &[f32],
        h1: &[f32],
        d_out: &[f32],
        grads: &mut MlpGrads,
    ) -> Vec<f32> {
        let mut d_h1 = vec![0.0f32; self.d_hid];
        for (k, &g) in d_out.iter().enumerate().take(self.d_lat) {
            grads.b2[k] += g;
            let w_row = &self.w2[k * self.d_hid..(k + 1) * self.d_hid];
            let gw_row = &mut grads.w2[k * self.d_hid..(k + 1) * self.d_hid];
            for i in 0..self.d_hid {
                gw_row[i] += g * h1[i];
                d_h1[i] += g * w_row[i];
            }
        }

        let mut d_x = vec![0.0f32; self.d_in];
        for i in 0..self.d_hid {
            if z1[i] <= 0.0 {
                continue;
            }
            let g = d_h1[i];
            grads.b1[i] += g;
            let w_row = &self.w1[i * self.d_in..(i + 1) * self.d_in];
            let gw_row = &mut grads.w1[i * self.d_in..(i + 1) * self.d_in];
            for j in 0..self.d_in {
                gw_row[j] += g * x[j];
                d_x[j] += g * w_row[j];
            }
        }
        d_x
    }

    /// Updates this target encoder via EMA: `self.p = tau * self.p + (1 - tau) * online.p`.
    pub fn ema_update(&mut self, online: &LatentEncoder, tau: f32) {
        assert_eq!(self.d_in, online.d_in, "d_in mismatch in ema_update");
        assert_eq!(self.d_hid, online.d_hid, "d_hid mismatch in ema_update");
        assert_eq!(self.d_lat, online.d_lat, "d_lat mismatch in ema_update");

        let one_minus_tau = 1.0 - tau;
        for (dst, src) in self.w1.iter_mut().zip(&online.w1) {
            *dst = tau * *dst + one_minus_tau * *src;
        }
        for (dst, src) in self.b1.iter_mut().zip(&online.b1) {
            *dst = tau * *dst + one_minus_tau * *src;
        }
        for (dst, src) in self.w2.iter_mut().zip(&online.w2) {
            *dst = tau * *dst + one_minus_tau * *src;
        }
        for (dst, src) in self.b2.iter_mut().zip(&online.b2) {
            *dst = tau * *dst + one_minus_tau * *src;
        }
    }

    fn is_valid(&self) -> bool {
        self.d_in > 0
            && self.d_hid > 0
            && self.d_lat > 0
            && self.w1.len() == self.d_hid * self.d_in
            && self.b1.len() == self.d_hid
            && self.w2.len() == self.d_lat * self.d_hid
            && self.b2.len() == self.d_lat
    }
}

/// Symbolic repair action in the Code-JEPA transition space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepairAction {
    ZeroTokenCompile,
    GuardMutation,
    FindReplPatch,
    TruncationEscalate,
    FullRewrite,
}

impl RepairAction {
    pub const ALL: [RepairAction; 5] = [
        Self::ZeroTokenCompile,
        Self::GuardMutation,
        Self::FindReplPatch,
        Self::TruncationEscalate,
        Self::FullRewrite,
    ];

    /// Returns a 5-dimensional one-hot encoding of the repair action.
    pub fn one_hot(self) -> [f32; 5] {
        let mut v = [0.0f32; 5];
        let idx = match self {
            Self::ZeroTokenCompile => 0,
            Self::GuardMutation => 1,
            Self::FindReplPatch => 2,
            Self::TruncationEscalate => 3,
            Self::FullRewrite => 4,
        };
        v[idx] = 1.0;
        v
    }
}

/// Compact diagnostic & structural features describing a code state (`DIM = 16`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CodeStateFeatures {
    pub num_fns: f32,
    pub num_sites: f32,
    pub failing_tests: f32,
    pub compile_errors: f32,
    pub truncated: f32,
    pub repeated_fp: f32,
    pub diag_bucket: usize,
}

impl CodeStateFeatures {
    pub const DIM: usize = 16;

    /// Canonical green passing state with zero errors, zero failing tests, and bucket 0.
    pub fn green_goal() -> Self {
        Self {
            num_fns: 4.0,
            num_sites: 4.0,
            failing_tests: 0.0,
            compile_errors: 0.0,
            truncated: 0.0,
            repeated_fp: 0.0,
            diag_bucket: 0,
        }
    }

    /// Encodes the 6 normalized continuous features followed by 10 one-hot diagnostic bucket slots.
    pub fn to_vec(&self) -> Vec<f32> {
        let mut v = vec![0.0f32; Self::DIM];
        let norm = |x: f32, half: f32| -> f32 {
            let xp = x.max(0.0);
            xp / (half + xp)
        };
        v[0] = norm(self.num_fns, 8.0);
        v[1] = norm(self.num_sites, 8.0);
        v[2] = norm(self.failing_tests, 2.0);
        v[3] = norm(self.compile_errors, 2.0);
        v[4] = self.truncated.clamp(0.0, 1.0);
        v[5] = norm(self.repeated_fp, 1.0);
        if self.diag_bucket < 10 {
            v[6 + self.diag_bucket] = 1.0;
        }
        v
    }
}

/// Single observed `(before, action, after)` repair transition.
#[derive(Clone, Debug)]
pub struct CodeTransition {
    pub before: CodeStateFeatures,
    pub action: RepairAction,
    pub after: CodeStateFeatures,
}

/// Per-step telemetry recorded during live CEGAR gate retries.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JepaStepTelemetry {
    pub attempt: usize,
    pub chosen_action: RepairAction,
    pub top_ranked_action: RepairAction,
    pub top_predicted_energy: f32,
    pub voe_surprise: Option<f32>,
    pub high_surprise_flagged: bool,
}

/// Deterministic FNV-1a 64-bit hash for mapping diagnostic text to a stable bucket.
fn fnv1a_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Parses Rust, TypeScript, and Python diagnostic text into compact [`CodeStateFeatures`].
pub fn extract_code_state_features(
    diag: &str,
    truncated: bool,
    repeated_fp: bool,
    attempt: usize,
) -> CodeStateFeatures {
    let mut compile_errors = 0.0f32;
    let mut failing_tests = 0.0f32;

    for line in diag.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let is_compile_line = trimmed.contains("error[E")
            || trimmed.contains("error TS")
            || trimmed.contains("SyntaxError")
            || trimmed.contains("NameError");
        if is_compile_line {
            compile_errors += 1.0;
        }

        let lower = trimmed.to_ascii_lowercase();
        let is_fail_line = trimmed.contains("FAILED")
            || trimmed.contains("AssertionError")
            || lower.contains("assertion")
            || lower.contains("panicked");
        if is_fail_line {
            failing_tests += 1.0;
        }
    }

    // Fallback for generic compiler error lines (avoid counting cargo's "error: test failed" summary).
    if compile_errors == 0.0
        && failing_tests == 0.0
        && diag.contains("error:")
        && !diag.contains("test failed")
    {
        compile_errors = 1.0;
    }

    let trimmed_diag = diag.trim();
    let diag_bucket = if trimmed_diag.is_empty() && !truncated && !repeated_fp {
        0
    } else {
        1 + (fnv1a_hash(trimmed_diag.as_bytes()) % 9) as usize
    };

    CodeStateFeatures {
        num_fns: 4.0,
        num_sites: (attempt.max(1) as f32).min(12.0),
        failing_tests,
        compile_errors,
        truncated: if truncated { 1.0 } else { 0.0 },
        repeated_fp: if repeated_fp { 1.0 } else { 0.0 },
        diag_bucket,
    }
}

/// Parameter gradient buffers matching a `LatentEncoder`.
struct MlpGrads {
    w1: Vec<f32>,
    b1: Vec<f32>,
    w2: Vec<f32>,
    b2: Vec<f32>,
}

impl MlpGrads {
    fn zeros_like(mlp: &LatentEncoder) -> Self {
        Self {
            w1: vec![0.0; mlp.w1.len()],
            b1: vec![0.0; mlp.b1.len()],
            w2: vec![0.0; mlp.w2.len()],
            b2: vec![0.0; mlp.b2.len()],
        }
    }

    fn sq_norm(&self) -> f32 {
        let sum_sq = |s: &[f32]| s.iter().map(|&v| v * v).sum::<f32>();
        sum_sq(&self.w1) + sum_sq(&self.b1) + sum_sq(&self.w2) + sum_sq(&self.b2)
    }
}

/// Adam optimizer state for a `LatentEncoder`'s parameter vectors.
struct MlpAdam {
    m_w1: Vec<f32>,
    v_w1: Vec<f32>,
    m_b1: Vec<f32>,
    v_b1: Vec<f32>,
    m_w2: Vec<f32>,
    v_w2: Vec<f32>,
    m_b2: Vec<f32>,
    v_b2: Vec<f32>,
}

impl MlpAdam {
    fn new(mlp: &LatentEncoder) -> Self {
        Self {
            m_w1: vec![0.0; mlp.w1.len()],
            v_w1: vec![0.0; mlp.w1.len()],
            m_b1: vec![0.0; mlp.b1.len()],
            v_b1: vec![0.0; mlp.b1.len()],
            m_w2: vec![0.0; mlp.w2.len()],
            v_w2: vec![0.0; mlp.w2.len()],
            m_b2: vec![0.0; mlp.b2.len()],
            v_b2: vec![0.0; mlp.b2.len()],
        }
    }

    fn step_slice(
        params: &mut [f32],
        grads: &[f32],
        m: &mut [f32],
        v: &mut [f32],
        lr: f32,
        bias_corr: (f32, f32),
        grad_scale: f32,
    ) {
        const BETA1: f32 = 0.9;
        const BETA2: f32 = 0.999;
        const EPS: f32 = 1e-8;
        let (b1_corr, b2_corr) = bias_corr;
        for i in 0..params.len() {
            let g = grads[i] * grad_scale;
            m[i] = BETA1 * m[i] + (1.0 - BETA1) * g;
            v[i] = BETA2 * v[i] + (1.0 - BETA2) * g * g;
            let m_hat = m[i] / b1_corr;
            let v_hat = v[i] / b2_corr;
            params[i] -= lr * m_hat / (v_hat.sqrt() + EPS);
        }
    }

    fn step(
        &mut self,
        mlp: &mut LatentEncoder,
        grads: &MlpGrads,
        lr: f32,
        step_idx: usize,
        grad_scale: f32,
    ) {
        let t = (step_idx + 1) as i32;
        let corr = (1.0 - 0.9f32.powi(t), 1.0 - 0.999f32.powi(t));
        Self::step_slice(
            &mut mlp.w1,
            &grads.w1,
            &mut self.m_w1,
            &mut self.v_w1,
            lr,
            corr,
            grad_scale,
        );
        Self::step_slice(
            &mut mlp.b1,
            &grads.b1,
            &mut self.m_b1,
            &mut self.v_b1,
            lr,
            corr,
            grad_scale,
        );
        Self::step_slice(
            &mut mlp.w2,
            &grads.w2,
            &mut self.m_w2,
            &mut self.v_w2,
            lr,
            corr,
            grad_scale,
        );
        Self::step_slice(
            &mut mlp.b2,
            &grads.b2,
            &mut self.m_b2,
            &mut self.v_b2,
            lr,
            corr,
            grad_scale,
        );
    }
}

/// Action-conditioned Code-JEPA World Model combining an online encoder, an I-JEPA EMA target
/// encoder, and an action-conditioned 2-layer MLP latent dynamics predictor.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CodeJepaWorldModel {
    pub online_encoder: LatentEncoder,
    pub target_encoder: LatentEncoder,
    pub predictor: LatentEncoder,
}

impl CodeJepaWorldModel {
    /// Creates a new `CodeJepaWorldModel` with `d_lat` latent dimensions and `d_hid` hidden units.
    pub fn new(d_lat: usize, d_hid: usize, seed: u64) -> Self {
        let online_encoder = LatentEncoder::new(CodeStateFeatures::DIM, d_hid, d_lat, seed);
        let target_encoder = online_encoder.clone();
        let predictor = LatentEncoder::new(
            d_lat + 5,
            d_hid,
            d_lat,
            seed.wrapping_add(0x9E37_79B9_7F4A_7C15),
        );
        Self {
            online_encoder,
            target_encoder,
            predictor,
        }
    }

    /// Deterministically pretrains a compact world model on canonical CEGAR repair transitions
    /// so cold-start rankings and VoE surprise detection work immediately in a few milliseconds.
    pub fn pretrained_default() -> Self {
        let mut data = Vec::new();
        let mk = |num_fns: f32,
                  num_sites: f32,
                  failing_tests: f32,
                  compile_errors: f32,
                  truncated: f32,
                  repeated_fp: f32,
                  diag_bucket: usize| CodeStateFeatures {
            num_fns,
            num_sites,
            failing_tests,
            compile_errors,
            truncated,
            repeated_fp,
            diag_bucket,
        };

        // Use two bucket sets shared across all fault types so the encoder relies on
        // semantic error/test/truncation/repeat features rather than overfitting to a bucket.
        for (variant, bucket) in [(0usize, 2usize), (1usize, 7usize)] {
            let fns = 4.0;
            let sites = 1.0 + (variant as f32) * 3.0;
            let green = mk(fns, sites, 0.0, 0.0, 0.0, 0.0, 0);

            let compile_err = mk(fns, sites, 0.0, 1.0 + (variant as f32), 0.0, 0.0, bucket);
            let guard_fail = mk(fns, sites, 1.0 + (variant as f32), 0.0, 0.0, 0.0, bucket);
            let truncated = mk(fns, sites, 0.0, 1.0, 1.0, 0.0, bucket);
            let repeat_err = mk(fns, sites, 2.0, 1.0, 0.0, 1.0, bucket);
            let complex_err = mk(fns, sites, 3.0, 3.0, 1.0, 1.0, bucket);

            // Canonical positive repair transitions:
            // 1. compile error -> ZeroTokenCompile -> green
            data.push(CodeTransition {
                before: compile_err.clone(),
                action: RepairAction::ZeroTokenCompile,
                after: green.clone(),
            });
            // 2. assertion/guard failure -> GuardMutation -> green
            data.push(CodeTransition {
                before: guard_fail.clone(),
                action: RepairAction::GuardMutation,
                after: green.clone(),
            });
            // 3. truncation -> TruncationEscalate -> green
            data.push(CodeTransition {
                before: truncated.clone(),
                action: RepairAction::TruncationEscalate,
                after: green.clone(),
            });
            // 4. repeated error -> FindReplPatch -> fewer failures
            data.push(CodeTransition {
                before: repeat_err.clone(),
                action: RepairAction::FindReplPatch,
                after: mk(fns, sites, 1.0, 0.0, 0.0, 0.0, bucket),
            });
            // 5. complex error -> FullRewrite -> green
            data.push(CodeTransition {
                before: complex_err.clone(),
                action: RepairAction::FullRewrite,
                after: green,
            });

            // Contrastive negative transitions so mismatched actions stay in fault states.
            for &act in &RepairAction::ALL {
                if act != RepairAction::ZeroTokenCompile {
                    data.push(CodeTransition {
                        before: compile_err.clone(),
                        action: act,
                        after: mk(fns, sites, 1.0, 2.0, 0.0, 1.0, bucket),
                    });
                }
                if act != RepairAction::GuardMutation {
                    data.push(CodeTransition {
                        before: guard_fail.clone(),
                        action: act,
                        after: mk(fns, sites, 3.0, 1.0, 0.0, 1.0, bucket),
                    });
                }
                if act != RepairAction::TruncationEscalate {
                    data.push(CodeTransition {
                        before: truncated.clone(),
                        action: act,
                        after: mk(fns, sites, 1.0, 2.0, 1.0, 1.0, bucket),
                    });
                }
            }
        }

        let mut model = Self::new(6, 16, 2026);
        let vicreg = VicRegConfig {
            inv_weight: 30.0,
            var_weight: 8.0,
            cov_weight: 1.0,
            gamma: 0.8,
            eps: 1e-4,
        };
        model.train_transitions(&data, 90, 0.025, 0.85, &vicreg);
        model
    }

    /// Trains the predictor and online encoder jointly via VICReg + stop-grad EMA target updates,
    /// returning `(first_epoch, last_epoch)` VICReg breakdowns.
    pub fn train_transitions(
        &mut self,
        data: &[CodeTransition],
        epochs: usize,
        lr: f32,
        ema_tau: f32,
        vicreg: &VicRegConfig,
    ) -> (VicRegBreakdown, VicRegBreakdown) {
        if data.is_empty() || epochs == 0 {
            return (VicRegBreakdown::default(), VicRegBreakdown::default());
        }

        let n = data.len();
        let d_lat = self.online_encoder.d_lat;
        let x_befores: Vec<Vec<f32>> = data.iter().map(|t| t.before.to_vec()).collect();
        let x_afters: Vec<Vec<f32>> = data.iter().map(|t| t.after.to_vec()).collect();
        let actions: Vec<[f32; 5]> = data.iter().map(|t| t.action.one_hot()).collect();

        let mut opt_enc = MlpAdam::new(&self.online_encoder);
        let mut opt_pred = MlpAdam::new(&self.predictor);

        let mut first_breakdown = VicRegBreakdown::default();
        let mut last_breakdown = VicRegBreakdown::default();

        let aux_cfg = VicRegConfig {
            inv_weight: 0.0,
            var_weight: 0.5 * vicreg.var_weight,
            cov_weight: 0.5 * vicreg.cov_weight,
            gamma: vicreg.gamma,
            eps: vicreg.eps,
        };

        for epoch in 0..epochs {
            let mut enc_caches = Vec::with_capacity(n);
            let mut pred_inputs = Vec::with_capacity(n);
            let mut pred_caches = Vec::with_capacity(n);
            let mut z_pred_flat = Vec::with_capacity(n * d_lat);
            let mut z_target_flat = Vec::with_capacity(n * d_lat);
            let mut z_after_online_flat = Vec::with_capacity(n * d_lat);
            let mut after_caches = Vec::with_capacity(n);

            for i in 0..n {
                let (ez1, eh1, z_b) = self.online_encoder.forward_cached(&x_befores[i]);
                let mut pin = Vec::with_capacity(d_lat + 5);
                pin.extend_from_slice(&z_b);
                pin.extend_from_slice(&actions[i]);
                let (pz1, ph1, z_p) = self.predictor.forward_cached(&pin);
                let z_t = self.target_encoder.encode(&x_afters[i]);
                let (az1, ah1, z_ao) = self.online_encoder.forward_cached(&x_afters[i]);

                z_pred_flat.extend_from_slice(&z_p);
                z_target_flat.extend_from_slice(&z_t);
                z_after_online_flat.extend_from_slice(&z_ao);

                enc_caches.push((ez1, eh1));
                pred_inputs.push(pin);
                pred_caches.push((pz1, ph1));
                after_caches.push((az1, ah1));
            }

            let (bd, grad_pred) =
                vicreg_loss_and_grad(&z_pred_flat, &z_target_flat, n, d_lat, vicreg);
            if epoch == 0 {
                first_breakdown = bd.clone();
            }
            last_breakdown = bd;

            let (_, grad_after_online) = vicreg_loss_and_grad(
                &z_after_online_flat,
                &z_after_online_flat,
                n,
                d_lat,
                &aux_cfg,
            );

            let mut enc_grads = MlpGrads::zeros_like(&self.online_encoder);
            let mut pred_grads = MlpGrads::zeros_like(&self.predictor);

            for i in 0..n {
                let d_out = &grad_pred[i * d_lat..(i + 1) * d_lat];
                let (ref pz1, ref ph1) = pred_caches[i];
                let d_pin = self.predictor.backward_accum(
                    &pred_inputs[i],
                    pz1,
                    ph1,
                    d_out,
                    &mut pred_grads,
                );
                let (ref ez1, ref eh1) = enc_caches[i];
                self.online_encoder.backward_accum(
                    &x_befores[i],
                    ez1,
                    eh1,
                    &d_pin[..d_lat],
                    &mut enc_grads,
                );

                let (ref az1, ref ah1) = after_caches[i];
                let d_ao = &grad_after_online[i * d_lat..(i + 1) * d_lat];
                self.online_encoder.backward_accum(
                    &x_afters[i],
                    az1,
                    ah1,
                    d_ao,
                    &mut enc_grads,
                );
            }

            let total_norm = (enc_grads.sq_norm() + pred_grads.sq_norm()).sqrt();
            const MAX_GRAD_NORM: f32 = 5.0;
            let grad_scale = if total_norm > MAX_GRAD_NORM {
                MAX_GRAD_NORM / total_norm
            } else {
                1.0
            };

            opt_enc.step(&mut self.online_encoder, &enc_grads, lr, epoch, grad_scale);
            opt_pred.step(&mut self.predictor, &pred_grads, lr, epoch, grad_scale);
            self.target_encoder.ema_update(&self.online_encoder, ema_tau);
        }

        (first_breakdown, last_breakdown)
    }

    /// Performs a lightweight online update on a single newly observed transition.
    pub fn observe_and_update(&mut self, transition: CodeTransition) {
        let cfg = VicRegConfig {
            inv_weight: 25.0,
            var_weight: 0.0,
            cov_weight: 0.0,
            gamma: 1.0,
            eps: 1e-4,
        };
        self.train_transitions(&[transition], 6, 3e-3, 0.98, &cfg);
    }

    /// Predicts the next latent state `z_{t+1}` given current `state` and `action`.
    pub fn predict_next_latent(&self, state: &CodeStateFeatures, action: RepairAction) -> Vec<f32> {
        let z = self.online_encoder.encode(&state.to_vec());
        let mut pin = Vec::with_capacity(z.len() + 5);
        pin.extend_from_slice(&z);
        pin.extend_from_slice(&action.one_hot());
        self.predictor.encode(&pin)
    }

    /// Computes V-JEPA Violation-of-Expectation (VoE) surprise: mean squared L2 distance
    /// between predicted next latent and `target_encoder.encode(observed_after.to_vec())`.
    pub fn voe_score(
        &self,
        before: &CodeStateFeatures,
        action: RepairAction,
        observed_after: &CodeStateFeatures,
    ) -> f32 {
        let pred = self.predict_next_latent(before, action);
        let target = self.target_encoder.encode(&observed_after.to_vec());
        let d_lat = pred.len().max(1) as f32;
        pred.iter()
            .zip(&target)
            .map(|(p, t)| {
                let d = p - t;
                d * d
            })
            .sum::<f32>()
            / d_lat
    }

    /// Ranks candidate actions ascending by MSE latent distance from predicted next state
    /// to `target_encoder.encode(goal.to_vec())`.
    pub fn rank_actions_to_goal(
        &self,
        state: &CodeStateFeatures,
        goal: &CodeStateFeatures,
        candidates: &[RepairAction],
    ) -> Vec<(RepairAction, f32)> {
        let z_goal = self.target_encoder.encode(&goal.to_vec());
        let d_lat = z_goal.len().max(1) as f32;
        let mut ranked: Vec<(RepairAction, f32)> = candidates
            .iter()
            .map(|&action| {
                let pred = self.predict_next_latent(state, action);
                let mse = pred
                    .iter()
                    .zip(&z_goal)
                    .map(|(p, g)| {
                        let d = p - g;
                        d * d
                    })
                    .sum::<f32>()
                    / d_lat;
                (action, mse)
            })
            .collect();
        ranked.sort_by(|a, b| a.1.total_cmp(&b.1));
        ranked
    }

    /// Predicts the next latent state `z_{t+1}` from a multi-step sliding context window
    /// (up to the last 4 observed `(state, action)` steps, recency-weighted).
    pub fn predict_from_context(&self, history: &[TrajectoryStep]) -> Vec<f32> {
        if history.is_empty() {
            return vec![0.0; self.online_encoder.d_lat];
        }
        const WEIGHTS: [f32; 4] = [0.55, 0.25, 0.12, 0.08];
        let win_len = history.len().min(4);
        let slice = &history[history.len() - win_len..];
        let mut z_ctx = vec![0.0f32; self.online_encoder.d_lat];
        let mut w_sum = 0.0f32;
        for (rev_idx, step) in slice.iter().rev().enumerate() {
            let w = WEIGHTS[rev_idx];
            let z = self.online_encoder.encode(&step.state.to_vec());
            for (acc, &zv) in z_ctx.iter_mut().zip(&z) {
                *acc += w * zv;
            }
            w_sum += w;
        }
        if w_sum > 0.0 {
            let inv = 1.0 / w_sum;
            for acc in &mut z_ctx {
                *acc *= inv;
            }
        }
        let mut pin = Vec::with_capacity(z_ctx.len() + 5);
        pin.extend_from_slice(&z_ctx);
        pin.extend_from_slice(&history[history.len() - 1].action.one_hot());
        self.predictor.encode(&pin)
    }

    /// Computes observed multi-step Violation-of-Expectation (`delta_voe`) surprise against
    /// a monotone-progress expectation baseline, plus code-physics permanence/oscillation drift.
    pub fn trajectory_voe_surprise(
        &self,
        history: &[TrajectoryStep],
        observed: &CodeStateFeatures,
        violation_threshold: f32,
    ) -> VoeSurpriseReport {
        if history.is_empty() {
            return VoeSurpriseReport {
                raw_surprise: 0.0,
                expected_baseline: 0.0,
                delta_voe: 0.0,
                context_drift: 0.0,
                is_violation: false,
            };
        }
        let pred = self.predict_from_context(history);
        let d_lat = pred.len().max(1) as f32;
        let mse = |a: &[f32], b: &[f32]| -> f32 {
            a.iter()
                .zip(b)
                .map(|(p, t)| {
                    let d = p - t;
                    d * d
                })
                .sum::<f32>()
                / d_lat
        };
        let z_obs = self.target_encoder.encode(&observed.to_vec());
        let raw_surprise = mse(&pred, &z_obs);

        let prev = &history[history.len() - 1].state;
        let exp_fail = (prev.failing_tests - 1.0).max(0.0);
        let exp_comp = (prev.compile_errors - 1.0).max(0.0);
        let plausible_after = CodeStateFeatures {
            num_fns: prev.num_fns,
            num_sites: prev.num_sites,
            failing_tests: exp_fail,
            compile_errors: exp_comp,
            truncated: 0.0,
            repeated_fp: 0.0,
            diag_bucket: if exp_fail == 0.0 && exp_comp == 0.0 {
                0
            } else {
                prev.diag_bucket
            },
        };
        let z_exp = self.target_encoder.encode(&plausible_after.to_vec());
        let expected_baseline = mse(&pred, &z_exp);
        let delta_voe = raw_surprise - expected_baseline;

        let reg_jump = (observed.failing_tests - prev.failing_tests).max(0.0)
            + (observed.compile_errors - prev.compile_errors).max(0.0);
        let sym_drop = (prev.num_fns - observed.num_fns).max(0.0) * 0.25;
        let osc_pen = if history.len() >= 2
            && (observed.failing_tests > 0.0 || observed.compile_errors > 0.0)
        {
            let pp = &history[history.len() - 2].state;
            if (observed.failing_tests - pp.failing_tests).abs() < 0.25
                && (observed.compile_errors - pp.compile_errors).abs() < 0.25
                && observed.diag_bucket == pp.diag_bucket
                && (prev.failing_tests - pp.failing_tests).abs() > 0.1
            {
                0.40
            } else {
                0.0
            }
        } else {
            0.0
        };
        let context_drift = (reg_jump + observed.repeated_fp) * 0.20 + sym_drop + osc_pen;
        let has_defect = observed.failing_tests > 0.0
            || observed.compile_errors > 0.0
            || observed.repeated_fp > 0.0
            || sym_drop > 0.25;
        let is_violation =
            has_defect && (delta_voe > violation_threshold || context_drift > 0.35);

        VoeSurpriseReport {
            raw_surprise,
            expected_baseline,
            delta_voe,
            context_drift,
            is_violation,
        }
    }

    /// Evaluates paired `(plausible_next, violated_next)` code-physics transitions using exact
    /// pairwise accuracy and Mann-Whitney AUROC.
    pub fn eval_paired_code_physics(&self, cases: &[PairedVoeCase]) -> PairedVoeEval {
        if cases.is_empty() {
            return PairedVoeEval {
                pairs_tested: 0,
                pairwise_accuracy: 0.0,
                auroc: 0.0,
                mean_plausible_voe: 0.0,
                mean_violated_voe: 0.0,
                margin: 0.0,
            };
        }
        let mut p_scores = Vec::with_capacity(cases.len());
        let mut v_scores = Vec::with_capacity(cases.len());
        let mut pair_ok = 0usize;
        for c in cases {
            let pr = self.trajectory_voe_surprise(&c.history, &c.plausible_next, 0.08);
            let vr = self.trajectory_voe_surprise(&c.history, &c.violated_next, 0.08);
            let ps = pr.delta_voe.max(0.0) + pr.context_drift;
            let vs = vr.delta_voe.max(0.0) + vr.context_drift;
            if vs > ps {
                pair_ok += 1;
            }
            p_scores.push(ps);
            v_scores.push(vs);
        }
        let mut auc_wins = 0.0f64;
        for &vs in &v_scores {
            for &ps in &p_scores {
                if vs > ps {
                    auc_wins += 1.0;
                } else if (vs - ps).abs() < 1e-12 {
                    auc_wins += 0.5;
                }
            }
        }
        let n = cases.len() as f64;
        let mean_p = p_scores.iter().sum::<f32>() / cases.len() as f32;
        let mean_v = v_scores.iter().sum::<f32>() / cases.len() as f32;
        PairedVoeEval {
            pairs_tested: cases.len(),
            pairwise_accuracy: pair_ok as f64 / n,
            auroc: auc_wins / (n * n),
            mean_plausible_voe: mean_p,
            mean_violated_voe: mean_v,
            margin: mean_v - mean_p,
        }
    }

    /// Validates internal layer dimensions before accepting a deserialized model.
    fn is_valid(&self) -> bool {
        self.online_encoder.is_valid()
            && self.target_encoder.is_valid()
            && self.predictor.is_valid()
            && self.online_encoder.d_in == CodeStateFeatures::DIM
            && self.target_encoder.d_in == CodeStateFeatures::DIM
            && self.online_encoder.d_lat == self.target_encoder.d_lat
            && self.predictor.d_in == self.online_encoder.d_lat + 5
            && self.predictor.d_lat == self.online_encoder.d_lat
    }

    /// Persists the world model weights to a JSON file, creating parent directories if needed.
    pub fn save_json(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        std::fs::write(path, json)
    }

    /// Loads a persisted world model from JSON, falling back to `pretrained_default()` on
    /// missing, unreadable, malformed, or dimension-mismatched files.
    pub fn load_or_default(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(contents) => match serde_json::from_str::<Self>(&contents) {
                Ok(model) if model.is_valid() => model,
                _ => Self::pretrained_default(),
            },
            Err(_) => Self::pretrained_default(),
        }
    }
}

/// Owner-side offline calibration of [`CodeJepaWorldModel`] from an `agd eval` result JSON.
/// Never touches customer ZDR traffic; operates solely on local benchmark JSON records.
pub fn calibrate_from_eval_result_json(json_str: &str) -> Result<(CodeJepaWorldModel, usize), String> {
    let v: serde_json::Value =
        serde_json::from_str(json_str).map_err(|e| format!("invalid eval JSON: {e}"))?;
    let runs = v
        .get("runs")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "eval JSON missing `runs` array".to_string())?;

    let mut transitions = Vec::new();
    for (idx, run) in runs.iter().enumerate() {
        let solved = run.get("solved").and_then(serde_json::Value::as_bool).unwrap_or(false);
        let calls = run.get("calls").and_then(serde_json::Value::as_u64).unwrap_or(1) as f32;
        let tool_errors = run
            .get("tool_errors")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as f32;
        let outcome = run
            .get("outcome")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let is_truncated = if outcome == "step_limit" { 1.0 } else { 0.0 };
        let label = run.get("label").and_then(serde_json::Value::as_str).unwrap_or("");

        let before = CodeStateFeatures {
            num_fns: (calls / 2.0).clamp(1.0, 16.0),
            num_sites: calls.clamp(1.0, 24.0),
            failing_tests: if solved { 1.0 } else { 2.0 },
            compile_errors: tool_errors.clamp(0.0, 8.0),
            truncated: is_truncated,
            repeated_fp: if tool_errors >= 2.0 { 1.0 } else { 0.0 },
            diag_bucket: (idx % 8) + 1,
        };
        let after = if solved {
            CodeStateFeatures::green_goal()
        } else {
            CodeStateFeatures {
                failing_tests: 1.0,
                compile_errors: (tool_errors * 0.5).clamp(0.0, 4.0),
                truncated: is_truncated,
                repeated_fp: 1.0,
                ..before.clone()
            }
        };
        let action = if label.starts_with('a') && solved {
            RepairAction::ZeroTokenCompile
        } else if is_truncated > 0.5 {
            RepairAction::TruncationEscalate
        } else if tool_errors > 0.0 {
            RepairAction::FindReplPatch
        } else {
            RepairAction::GuardMutation
        };
        transitions.push(CodeTransition { before, action, after });
    }
    if transitions.is_empty() {
        return Err("eval JSON contained zero runs".to_string());
    }

    let mut model = CodeJepaWorldModel::pretrained_default();
    let count = transitions.len();
    model.train_transitions(&transitions, 20, 0.005, 0.99, &VicRegConfig::default());
    Ok((model, count))
}

impl CodeJepaWorldModel {
    /// Adaptive energy-based relaxation loop (Modern Hopfield / Spinformer-style damping):
    /// iteratively relaxes latent `z` toward the predicted next state and halts early once
    /// `|E_cur - E_prev| < eps`. Returns `(steps_taken, final_energy)`.
    pub fn energy_relax_steps(
        &self,
        state: &CodeStateFeatures,
        goal: &CodeStateFeatures,
        action: RepairAction,
        max_steps: usize,
        eps: f32,
    ) -> (usize, f32) {
        if max_steps == 0 {
            return (0, 0.0);
        }
        let mut z = self.online_encoder.encode(&state.to_vec());
        let z_target = self.predict_next_latent(state, action);
        let z_goal = self.target_encoder.encode(&goal.to_vec());
        let mse = |a: &[f32], b: &[f32]| -> f32 {
            let n = a.len().min(b.len()).max(1);
            a.iter().zip(b.iter()).map(|(x, y)| (x - y) * (x - y)).sum::<f32>() / (n as f32)
        };
        let mut prev_e = mse(&z, &z_goal);
        for step in 1..=max_steps {
            for (zi, &zt) in z.iter_mut().zip(z_target.iter()) {
                *zi += 0.5 * (zt - *zi);
            }
            let cur_e = mse(&z, &z_goal);
            if (cur_e - prev_e).abs() < eps {
                return (step, cur_e);
            }
            prev_e = cur_e;
        }
        (max_steps, prev_e)
    }
}

/// Log-scaled inverse-temperature attention sharpness (`beta = base_beta * max(1, ln(max(N, 2)))`)
/// inspired by Geshkovski et al. (`arXiv:2312.10794`) to keep long contexts inside the productive
/// metastable multi-cluster regime instead of collapsing into a single cluster.
pub fn log_scaled_attention_beta(seq_len: usize, base_beta: f32) -> f32 {
    let base = if base_beta.is_finite() && base_beta > 0.0 {
        base_beta
    } else {
        1.0
    };
    base * ((seq_len.max(2) as f32).ln().max(1.0))
}

/// Mean pairwise angular distance `1 - <z_i, z_j>` on the unit sphere `S^{d-1}` (`arXiv:2312.10794`).
/// Returns `0.0` under complete rank collapse and `~1.0` when latent clusters remain well separated.
pub fn latent_cluster_dispersion(embeddings: &[Vec<f32>]) -> f32 {
    let n = embeddings.len();
    if n < 2 {
        return 0.0;
    }
    let norm_vec = |v: &[f32]| -> Vec<f32> {
        let len = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if len > 1e-6 {
            v.iter().map(|x| x / len).collect()
        } else {
            vec![0.0; v.len()]
        }
    };
    let normed: Vec<Vec<f32>> = embeddings.iter().map(|e| norm_vec(e)).collect();
    let mut sum_dist = 0.0f32;
    let mut pairs = 0usize;
    for i in 0..n {
        for j in (i + 1)..n {
            let d = normed[i].len().min(normed[j].len());
            if d == 0 {
                continue;
            }
            let dot: f32 = (0..d).map(|k| normed[i][k] * normed[j][k]).sum();
            sum_dist += (1.0 - dot.clamp(-1.0, 1.0)).max(0.0);
            pairs += 1;
        }
    }
    if pairs == 0 {
        0.0
    } else {
        sum_dist / (pairs as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn pretrained_default_ranks_expected_repair_actions_first() {
        let t0 = Instant::now();
        let model = CodeJepaWorldModel::pretrained_default();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!("CodeJepaWorldModel::pretrained_default() cold-start init: {elapsed_ms:.2} ms");

        let goal = CodeStateFeatures::green_goal();

        let compile_state = extract_code_state_features(
            "error[E0308]: mismatched types\n  --> src/lib.rs:12:5",
            false,
            false,
            1,
        );
        let compile_ranked =
            model.rank_actions_to_goal(&compile_state, &goal, &RepairAction::ALL);
        println!("compile_err ranking: {compile_ranked:?}");
        assert_eq!(
            compile_ranked[0].0,
            RepairAction::ZeroTokenCompile,
            "expected ZeroTokenCompile #1 for compile error, got {compile_ranked:?}"
        );

        let guard_state = extract_code_state_features(
            "thread 'tests::bounds' panicked at 'assertion failed: x < len'\ntest tests::bounds ... FAILED",
            false,
            false,
            1,
        );
        let guard_ranked = model.rank_actions_to_goal(&guard_state, &goal, &RepairAction::ALL);
        println!("guard_fail ranking: {guard_ranked:?}");
        assert_eq!(
            guard_ranked[0].0,
            RepairAction::GuardMutation,
            "expected GuardMutation #1 for assertion/guard failure, got {guard_ranked:?}"
        );

        let trunc_state =
            extract_code_state_features("error[E0425]: cannot find value `x`", true, false, 1);
        let trunc_ranked = model.rank_actions_to_goal(&trunc_state, &goal, &RepairAction::ALL);
        println!("truncated ranking: {trunc_ranked:?}");
        assert_eq!(
            trunc_ranked[0].0,
            RepairAction::TruncationEscalate,
            "expected TruncationEscalate #1 for truncated output, got {trunc_ranked:?}"
        );
    }

    #[test]
    fn extract_code_state_features_classifies_rust_ts_python_diagnostics() {
        let rust_diag =
            "error[E0308]: mismatched types\nerror[E0425]: cannot find value `foo` in this scope";
        let rust_feat = extract_code_state_features(rust_diag, false, false, 1);
        assert_eq!(rust_feat.compile_errors, 2.0);
        assert_eq!(rust_feat.failing_tests, 0.0);
        assert_eq!(rust_feat.truncated, 0.0);
        assert_eq!(rust_feat.repeated_fp, 0.0);
        assert!(rust_feat.diag_bucket < 10);

        let ts_diag = "src/index.ts(14,7): error TS2322: Type 'string' is not assignable to type 'number'.";
        let ts_feat = extract_code_state_features(ts_diag, true, false, 2);
        assert_eq!(ts_feat.compile_errors, 1.0);
        assert_eq!(ts_feat.failing_tests, 0.0);
        assert_eq!(ts_feat.truncated, 1.0);
        assert_eq!(ts_feat.repeated_fp, 0.0);
        assert!(ts_feat.diag_bucket < 10);

        let py_syntax = "SyntaxError: invalid syntax\nNameError: name 'bar' is not defined";
        let py_syntax_feat = extract_code_state_features(py_syntax, false, true, 3);
        assert_eq!(py_syntax_feat.compile_errors, 2.0);
        assert_eq!(py_syntax_feat.repeated_fp, 1.0);
        assert!(py_syntax_feat.diag_bucket < 10);

        let py_test = "FAILED tests/test_math.py::test_div\nAssertionError: assert 2 == 3";
        let py_test_feat = extract_code_state_features(py_test, false, false, 2);
        assert_eq!(py_test_feat.compile_errors, 0.0);
        assert_eq!(py_test_feat.failing_tests, 2.0);
        assert!(py_test_feat.diag_bucket < 10);

        // Deterministic diag_bucket
        let rust_feat_again = extract_code_state_features(rust_diag, false, false, 1);
        assert_eq!(rust_feat.diag_bucket, rust_feat_again.diag_bucket);
    }

    #[test]
    fn voe_surprise_flags_regressive_retry_and_online_update_persists_json() {
        let mut model = CodeJepaWorldModel::pretrained_default();
        let goal = CodeStateFeatures::green_goal();

        let compile_before = extract_code_state_features(
            "error[E0308]: mismatched types",
            false,
            false,
            1,
        );
        let expected_voe = model.voe_score(&compile_before, RepairAction::ZeroTokenCompile, &goal);

        let regressive_after = CodeStateFeatures {
            num_fns: 4.0,
            num_sites: 3.0,
            failing_tests: 4.0,
            compile_errors: 4.0,
            truncated: 1.0,
            repeated_fp: 1.0,
            diag_bucket: 9,
        };
        let regressive_voe =
            model.voe_score(&compile_before, RepairAction::ZeroTokenCompile, &regressive_after);
        println!(
            "VoE scores: expected={expected_voe:.4}, regressive={regressive_voe:.4}"
        );
        assert!(
            expected_voe < 0.5,
            "expected low VoE for canonical green transition, got {expected_voe}"
        );
        assert!(
            regressive_voe > 0.5 && regressive_voe > expected_voe,
            "expected high VoE (>0.5) for regressive transition, got {regressive_voe}"
        );

        model.observe_and_update(CodeTransition {
            before: compile_before.clone(),
            action: RepairAction::ZeroTokenCompile,
            after: regressive_after.clone(),
        });
        let post_update_voe =
            model.voe_score(&compile_before, RepairAction::ZeroTokenCompile, &regressive_after);
        println!("VoE after online observe_and_update: {post_update_voe:.4}");
        assert!(
            post_update_voe < regressive_voe,
            "expected online update to reduce VoE on observed transition ({post_update_voe} vs {regressive_voe})"
        );

        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("jepa_world_model.json");
        model.save_json(&path).expect("save_json");

        let loaded = CodeJepaWorldModel::load_or_default(&path);
        let loaded_voe =
            loaded.voe_score(&compile_before, RepairAction::ZeroTokenCompile, &regressive_after);
        assert!(
            (loaded_voe - post_update_voe).abs() < 1e-6,
            "loaded model VoE mismatch: {loaded_voe} vs {post_update_voe}"
        );

        // Missing and invalid files gracefully fall back to pretrained_default()
        let missing = CodeJepaWorldModel::load_or_default(&tmp.path().join("missing.json"));
        assert_eq!(missing.online_encoder.d_in, CodeStateFeatures::DIM);

        let invalid_path = tmp.path().join("corrupt.json");
        std::fs::write(&invalid_path, "{ not valid json").expect("write corrupt");
        let fallback = CodeJepaWorldModel::load_or_default(&invalid_path);
        assert_eq!(fallback.online_encoder.d_in, CodeStateFeatures::DIM);
    }

    #[test]
    fn calibrate_from_eval_result_json_trains_healthy_latents() {
        let sample = r#"{
            "runs": [
                { "label": "a@100", "outcome": "solved", "solved": true, "calls": 4, "tool_errors": 0 },
                { "label": "b", "outcome": "step_limit", "solved": false, "calls": 16, "tool_errors": 3 },
                { "label": "a@100", "outcome": "solved", "solved": true, "calls": 5, "tool_errors": 1 },
                { "label": "b", "outcome": "check_failed", "solved": false, "calls": 8, "tool_errors": 2 }
            ]
        }"#;
        let (model, count) = calibrate_from_eval_result_json(sample).expect("calibrate");
        assert_eq!(count, 4);
        let z = model.online_encoder.encode(&CodeStateFeatures::green_goal().to_vec());
        let (min_std, _) = compute_stats(&z, 1, z.len(), 1e-4);
        assert!(min_std.is_finite());
        assert!(calibrate_from_eval_result_json("{}").is_err());
    }

    #[test]
    fn transformer_dynamics_beta_scaling_and_dispersion_detect_collapse() {
        let b_small = log_scaled_attention_beta(4, 1.0);
        let b_large = log_scaled_attention_beta(1_024, 1.0);
        assert!(b_large > b_small * 4.0);

        let collapsed = vec![vec![1.0, 0.0, 0.0], vec![2.0, 0.0, 0.0], vec![3.0, 0.0, 0.0]];
        assert!(latent_cluster_dispersion(&collapsed) < 1e-4);

        let orthogonal = vec![vec![1.0, 0.0, 0.0], vec![0.0, 1.0, 0.0], vec![0.0, 0.0, 1.0]];
        assert!((latent_cluster_dispersion(&orthogonal) - 1.0).abs() < 1e-4);

        let model = CodeJepaWorldModel::pretrained_default();
        let goal = CodeStateFeatures::green_goal();
        let (steps, energy) =
            model.energy_relax_steps(&goal, &goal, RepairAction::ZeroTokenCompile, 12, 1e-3);
        assert!((1..=12).contains(&steps) && energy.is_finite());
    }

    #[test]
    fn pretrained_model_paired_code_physics_voe_achieves_high_auroc() {
        let model = CodeJepaWorldModel::pretrained_default();
        let cases = default_code_physics_pairs();
        let ev = model.eval_paired_code_physics(&cases);
        assert!(ev.pairwise_accuracy >= 0.85, "pairwise_accuracy low: {ev:?}");
        assert!(ev.auroc >= 0.85, "auroc low: {ev:?}");
        assert!(ev.margin > 0.0, "margin <= 0: {ev:?}");
    }
}

/// One observed `(state, action)` step in a multi-step JEPA latent context window.
#[derive(Clone, Debug)]
pub struct TrajectoryStep {
    pub state: CodeStateFeatures,
    pub action: RepairAction,
}

/// Observed multi-step Violation-of-Expectation surprise report.
#[derive(Clone, Copy, Debug)]
pub struct VoeSurpriseReport {
    pub raw_surprise: f32,
    pub expected_baseline: f32,
    pub delta_voe: f32,
    pub context_drift: f32,
    pub is_violation: bool,
}

/// Paired plausible vs. physically violated code transition case (arXiv:2502.11831 style).
#[derive(Clone, Debug)]
pub struct PairedVoeCase {
    pub name: &'static str,
    pub history: Vec<TrajectoryStep>,
    pub plausible_next: CodeStateFeatures,
    pub violated_next: CodeStateFeatures,
}

/// Evaluation metrics across paired code-physics VoE cases.
#[derive(Clone, Copy, Debug)]
pub struct PairedVoeEval {
    pub pairs_tested: usize,
    pub pairwise_accuracy: f64,
    pub auroc: f64,
    pub mean_plausible_voe: f32,
    pub mean_violated_voe: f32,
    pub margin: f32,
}

/// Canonical 8-pair code-physics benchmark testing symbol permanence, monotone convergence,
/// compile solidity, non-oscillation, refactor stability, and green retention.
pub fn default_code_physics_pairs() -> Vec<PairedVoeCase> {
    let mk = |fns: f32, sites: f32, fail: f32, comp: f32, trunc: f32, rep: f32, db: usize| {
        CodeStateFeatures {
            num_fns: fns,
            num_sites: sites,
            failing_tests: fail,
            compile_errors: comp,
            truncated: trunc,
            repeated_fp: rep,
            diag_bucket: db,
        }
    };
    vec![
        PairedVoeCase {
            name: "symbol_permanence",
            history: vec![TrajectoryStep {
                state: mk(6.0, 4.0, 1.0, 0.0, 0.0, 0.0, 2),
                action: RepairAction::FindReplPatch,
            }],
            plausible_next: mk(6.0, 4.0, 0.0, 0.0, 0.0, 0.0, 0),
            violated_next: mk(3.0, 4.0, 2.0, 1.0, 0.0, 0.0, 2),
        },
        PairedVoeCase {
            name: "monotone_test_convergence",
            history: vec![
                TrajectoryStep { state: mk(5.0, 3.0, 3.0, 0.0, 0.0, 0.0, 2), action: RepairAction::FindReplPatch },
                TrajectoryStep { state: mk(5.0, 3.0, 2.0, 0.0, 0.0, 0.0, 2), action: RepairAction::FindReplPatch },
            ],
            plausible_next: mk(5.0, 3.0, 1.0, 0.0, 0.0, 0.0, 2),
            violated_next: mk(5.0, 3.0, 5.0, 0.0, 0.0, 0.0, 2),
        },
        PairedVoeCase {
            name: "compile_solidity",
            history: vec![TrajectoryStep {
                state: mk(4.0, 2.0, 0.0, 1.0, 0.0, 0.0, 1),
                action: RepairAction::ZeroTokenCompile,
            }],
            plausible_next: mk(4.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0),
            violated_next: mk(4.0, 2.0, 0.0, 4.0, 0.0, 1.0, 1),
        },
        PairedVoeCase {
            name: "non_oscillation",
            history: vec![
                TrajectoryStep { state: mk(5.0, 4.0, 2.0, 0.0, 0.0, 0.0, 2), action: RepairAction::FindReplPatch },
                TrajectoryStep { state: mk(5.0, 4.0, 1.0, 0.0, 0.0, 0.0, 2), action: RepairAction::FindReplPatch },
            ],
            plausible_next: mk(5.0, 4.0, 0.0, 0.0, 0.0, 0.0, 0),
            violated_next: mk(5.0, 4.0, 2.0, 0.0, 0.0, 1.0, 2),
        },
        PairedVoeCase {
            name: "refactor_stability",
            history: vec![TrajectoryStep {
                state: mk(8.0, 6.0, 1.0, 0.0, 0.0, 0.0, 2),
                action: RepairAction::FindReplPatch,
            }],
            plausible_next: mk(8.0, 6.0, 0.0, 0.0, 0.0, 0.0, 0),
            violated_next: mk(5.0, 6.0, 3.0, 2.0, 0.0, 0.0, 1),
        },
        PairedVoeCase {
            name: "diag_stability",
            history: vec![TrajectoryStep {
                state: mk(3.0, 2.0, 1.0, 0.0, 0.0, 0.0, 2),
                action: RepairAction::GuardMutation,
            }],
            plausible_next: mk(3.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0),
            violated_next: mk(3.0, 2.0, 2.0, 1.0, 1.0, 1.0, 3),
        },
        PairedVoeCase {
            name: "green_retention",
            history: vec![TrajectoryStep {
                state: mk(4.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0),
                action: RepairAction::ZeroTokenCompile,
            }],
            plausible_next: mk(4.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0),
            violated_next: mk(4.0, 2.0, 2.0, 2.0, 0.0, 0.0, 1),
        },
        PairedVoeCase {
            name: "multi_site_convergence",
            history: vec![
                TrajectoryStep { state: mk(7.0, 5.0, 4.0, 1.0, 0.0, 0.0, 1), action: RepairAction::FullRewrite },
                TrajectoryStep { state: mk(7.0, 5.0, 2.0, 0.0, 0.0, 0.0, 2), action: RepairAction::FindReplPatch },
            ],
            plausible_next: mk(7.0, 5.0, 1.0, 0.0, 0.0, 0.0, 2),
            violated_next: mk(7.0, 5.0, 4.0, 3.0, 0.0, 1.0, 1),
        },
    ]
}
