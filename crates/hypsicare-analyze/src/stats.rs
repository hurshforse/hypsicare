//! Small robust-statistics helpers (median, MAD, Theil-Sen slope). Everything works on finite values and
//! returns `None` rather than inventing a number when the input is too small.

/// Scale that makes the MAD a consistent estimator of the standard deviation for normal data.
pub(crate) const MAD_SCALE: f64 = 1.482_602_218_505_602;

/// Drops non-finite values.
pub(crate) fn finite_only(values: &[f64]) -> Vec<f64> {
    values.iter().copied().filter(|v| v.is_finite()).collect()
}

/// Median of the finite values; `None` for an empty input.
pub(crate) fn median(values: &[f64]) -> Option<f64> {
    let mut v = finite_only(values);
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    Some(if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 })
}

/// Median absolute deviation around `center`, scaled by [`MAD_SCALE`].
pub(crate) fn mad_scaled(values: &[f64], center: f64) -> Option<f64> {
    let dev: Vec<f64> = finite_only(values).iter().map(|v| (v - center).abs()).collect();
    median(&dev).map(|m| m * MAD_SCALE)
}

/// How far a window sits from a baseline, in robust units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Shift {
    pub(crate) baseline_median: f64,
    pub(crate) window_median: f64,
    pub(crate) baseline_mad: f64,
    /// `window_median - baseline_median`.
    pub(crate) delta: f64,
    /// `delta / max(baseline_mad, floor)`.
    pub(crate) z: f64,
}

/// Robust shift of `window` against `baseline`. `floor` is the smallest spread that counts (a noiseless
/// baseline must not make every flicker look infinite); it is also what keeps a zero MAD harmless.
pub(crate) fn robust_shift(baseline: &[f64], window: &[f64], floor: f64) -> Option<Shift> {
    let bm = median(baseline)?;
    let wm = median(window)?;
    let mad = mad_scaled(baseline, bm)?;
    let spread = mad.max(floor.abs()).max(f64::MIN_POSITIVE);
    let delta = wm - bm;
    Some(Shift { baseline_median: bm, window_median: wm, baseline_mad: mad, delta, z: delta / spread })
}

/// Theil-Sen slope (median of pairwise slopes) of `(x, y)` points; at most 160 points are used (evenly
/// thinned), so the cost is bounded. `None` below three points or without any x spread.
pub(crate) fn theil_sen_slope(points: &[(f64, f64)]) -> Option<f64> {
    let pts: Vec<(f64, f64)> = points.iter().copied().filter(|(x, y)| x.is_finite() && y.is_finite()).collect();
    if pts.len() < 3 {
        return None;
    }
    let step = pts.len().div_ceil(160).max(1);
    let thin: Vec<(f64, f64)> = pts.iter().copied().step_by(step).collect();
    let mut slopes = Vec::with_capacity(thin.len() * thin.len() / 2);
    for (i, a) in thin.iter().enumerate() {
        for b in &thin[i + 1..] {
            let dx = b.0 - a.0;
            if dx.abs() > f64::EPSILON {
                slopes.push((b.1 - a.1) / dx);
            }
        }
    }
    median(&slopes)
}

/// `Some(x)` only for finite `x` (keeps NaN/inf out of serialised output).
pub(crate) fn finite(x: f64) -> Option<f64> {
    x.is_finite().then_some(x)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median_and_mad() {
        assert_eq!(median(&[]), None);
        assert_eq!(median(&[f64::NAN, f64::INFINITY]), None);
        assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&[4.0, 1.0, 2.0, 3.0]), Some(2.5));
        let m = mad_scaled(&[1.0, 2.0, 3.0, 4.0, 100.0], 3.0).unwrap();
        assert!((m - MAD_SCALE).abs() < 1e-9, "outlier does not move the MAD: {m}");
    }

    #[test]
    fn shifts_use_a_floor() {
        let base = vec![50.0; 20];
        let s = robust_shift(&base, &[58.0; 5], 1.0).unwrap();
        assert_eq!(s.delta, 8.0);
        assert!((s.z - 8.0).abs() < 1e-9);
        assert!(robust_shift(&[], &[1.0], 1.0).is_none());
        let noisy: Vec<f64> = (0..20).map(|i| 50.0 + f64::from(i % 5)).collect();
        let s = robust_shift(&noisy, &[52.0; 4], 0.5).unwrap();
        assert!(s.z.abs() < 2.0);
    }

    #[test]
    fn slope_of_a_ramp_and_of_noise() {
        let ramp: Vec<(f64, f64)> = (0..30).map(|i| (f64::from(i) * 60.0, 40.0 + f64::from(i) * 0.5)).collect();
        let s = theil_sen_slope(&ramp).unwrap();
        assert!((s - 0.5 / 60.0).abs() < 1e-9);
        let flat: Vec<(f64, f64)> = (0..30).map(|i| (f64::from(i), 40.0)).collect();
        assert_eq!(theil_sen_slope(&flat), Some(0.0));
        assert_eq!(theil_sen_slope(&ramp[..2]), None);
        assert_eq!(theil_sen_slope(&[(1.0, 1.0), (1.0, 2.0), (1.0, 3.0)]), None);
    }
}
