//! Temporal decay. Evergreen sources are exempt.
//!
//! Decay is a voter, not a second store.

pub fn temporal_decay(source: &str, age_days: f64, half_life_days: Option<f64>) -> f64 {
    if matches!(source, "global" | "workspace" | "user" | "evergreen") {
        return 1.0;
    }
    let Some(half) = half_life_days else {
        return 1.0;
    };
    if !half.is_finite() || half <= 0.0 {
        return 1.0;
    }
    if !age_days.is_finite() {
        return if age_days.is_infinite() && age_days.is_sign_positive() {
            0.0
        } else {
            1.0
        };
    }
    rgsafemath_core::pow_certified(2.0, -age_days.max(0.0) / half)
}

/// FSRS-4.5 forgetting curve: the probability a claim reviewed `elapsed_days`
/// ago with stability `stability_days` is still recalled,
/// `(1 + 19/81 * t/S)^(-1/2)`, so `R(S) = 0.9`
/// (doi:10.1145/3534678.3539081). Power-law forgetting after Wixted and
/// Ebbesen (doi:10.1111/j.1467-9280.1991.tb00175.x).
pub fn retrievability(elapsed_days: f64, stability_days: f64) -> f64 {
    let stability = if stability_days.is_finite() && stability_days > 0.0 {
        stability_days
    } else {
        1.0
    };
    if !elapsed_days.is_finite() {
        return if elapsed_days.is_infinite() && elapsed_days.is_sign_positive() {
            0.0
        } else {
            1.0
        };
    }
    rgsafemath_core::pow_certified(1.0 + 19.0 / 81.0 * elapsed_days.max(0.0) / stability, -0.5)
}

/// The least a retrievability weight scales a score by. A forgotten claim is
/// still found when nothing else answers.
pub const RETRIEVABILITY_FLOOR: f64 = 0.25;

/// FSRS-6 parameters: trainable forgetting-curve exponent `w20` and short-term
/// same-day review stability weights `w17..=w19` (Ye et al., FSRS-6, 2025).
///
/// The forgetting curve generalizes FSRS-4.5's fixed `-0.5` exponent to
/// `R(t, S) = (1 + factor * t / S)^(-w20)` where `factor = 0.9^(-1/w20) - 1`,
/// preserving the invariant `R(S, S) = 0.9` for every `w20 > 0`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fsrs6Params {
    /// Forgetting-curve decay exponent (FSRS-6 default: 0.1542).
    pub w20: f64,
    /// Same-day stability grade scaling (`w17`, default: 0.51655).
    pub w17: f64,
    /// Same-day stability grade offset (`w18`, default: 0.66210).
    pub w18: f64,
    /// Same-day stability damping exponent (`w19`, default: 0.05290).
    pub w19: f64,
    /// Minimum stability in days after any update.
    pub min_stability: f64,
}

impl Default for Fsrs6Params {
    fn default() -> Self {
        Self {
            w20: 0.1542,
            w17: 0.51655,
            w18: 0.66210,
            w19: 0.05290,
            min_stability: 0.01,
        }
    }
}

/// FSRS-6 retrievability with the published default `w20 = 0.1542`:
/// `(1 + factor * t / S)^(-w20)` with `factor = 0.9^(-1/w20) - 1`, so
/// `R(0, S) = 1.0` and `R(S, S) = 0.9`.
#[must_use]
pub fn retrievability_fsrs6(elapsed_days: f64, stability_days: f64) -> f64 {
    retrievability_fsrs6_with(elapsed_days, stability_days, Fsrs6Params::default())
}

/// FSRS-6 retrievability with caller-supplied parameters.
#[must_use]
pub fn retrievability_fsrs6_with(
    elapsed_days: f64,
    stability_days: f64,
    params: Fsrs6Params,
) -> f64 {
    let stability = if stability_days.is_finite() && stability_days > 0.0 {
        stability_days
    } else {
        1.0
    };
    if !elapsed_days.is_finite() {
        return if elapsed_days.is_infinite() && elapsed_days.is_sign_positive() {
            0.0
        } else {
            1.0
        };
    }
    let decay = if params.w20.is_finite() && params.w20 > 0.0 {
        params.w20
    } else {
        Fsrs6Params::default().w20
    };
    let factor = rgsafemath_core::pow_certified(0.9_f64, -1.0 / decay) - 1.0;
    rgsafemath_core::pow_certified(1.0 + factor * elapsed_days.max(0.0) / stability, -decay)
}

/// FSRS-6 short-term (same-day) stability transition:
/// `S' = S * exp(w17 * (grade - 3 + w18)) * S^(-w19)` where `grade` is in
/// `{1 (Again), 2 (Hard), 3 (Good), 4 (Easy)}`.
///
/// For `grade >= 3` (recalled), stability is bounded below by the prior
/// stability so a successful same-day recall never shrinks stability.
#[must_use]
pub fn fsrs6_same_day_stability(stability_days: f64, grade: u8, params: Fsrs6Params) -> f64 {
    let s = if stability_days.is_finite() && stability_days > 0.0 {
        stability_days.max(params.min_stability)
    } else {
        1.0
    };
    let g = f64::from(grade.clamp(1, 4));
    let inc = rgsafemath_core::exp_certified(params.w17 * (g - 3.0 + params.w18))
        * rgsafemath_core::pow_certified(s, -params.w19);
    let inc = if grade >= 3 { inc.max(1.0) } else { inc };
    (s * inc).max(params.min_stability)
}

/// Next stability under FSRS-6: dispatches to [`fsrs6_same_day_stability`]
/// when `elapsed_days < 1.0`, otherwise applies a retrievability-aware spacing
/// gain on recall (`grade >= 3`) or a lapse floor (`grade < 3`).
#[must_use]
pub fn fsrs6_next_stability(
    stability_days: f64,
    elapsed_days: f64,
    grade: u8,
    params: Fsrs6Params,
) -> f64 {
    let s = if stability_days.is_finite() && stability_days > 0.0 {
        stability_days.max(params.min_stability)
    } else {
        1.0
    };
    if elapsed_days.is_finite() && elapsed_days < 1.0 {
        return fsrs6_same_day_stability(s, grade, params);
    }
    let r = retrievability_fsrs6_with(elapsed_days, s, params);
    let next = match grade.clamp(1, 4) {
        1 => (s * 0.5 * (1.0 + (1.0 - r).max(0.0) * 0.25)).max(params.min_stability),
        2 => s * (1.0 + 0.4 * (1.0 - r).max(0.05)),
        3 => s * (1.0 + 1.5 * rgsafemath_core::expm1_certified(1.0 - r).max(0.1)),
        _ => s * (1.0 + 2.2 * rgsafemath_core::expm1_certified(1.0 - r).max(0.2)),
    };
    next.max(params.min_stability)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retrievability_is_nine_tenths_at_one_stability() {
        assert!((retrievability(0.0, 3.0) - 1.0).abs() < 1e-12);
        assert!((retrievability(3.0, 3.0) - 0.9).abs() < 1e-9);
        let far = retrievability(30.0, 3.0);
        assert!((far - 0.5467).abs() < 1e-3, "{far}");
        assert!(retrievability(1.0, 1.0) > retrievability(2.0, 1.0));
        assert!((retrievability(1.0, 0.0) - 0.9).abs() < 1e-9);
    }

    #[test]
    fn fsrs6_preserves_point_nine_invariant_and_flatter_tail() {
        assert!((retrievability_fsrs6(0.0, 5.0) - 1.0).abs() < 1e-12);
        assert!((retrievability_fsrs6(5.0, 5.0) - 0.9).abs() < 1e-9);
        // Custom trainable exponent also satisfies R(S, S) == 0.9.
        let custom = Fsrs6Params {
            w20: 0.35,
            ..Fsrs6Params::default()
        };
        assert!((retrievability_fsrs6_with(7.0, 7.0, custom) - 0.9).abs() < 1e-9);
        // Monotone decreasing in elapsed time and increasing in stability.
        assert!(retrievability_fsrs6(2.0, 5.0) > retrievability_fsrs6(10.0, 5.0));
        assert!(retrievability_fsrs6(10.0, 20.0) > retrievability_fsrs6(10.0, 5.0));
        // Smaller w20 (0.1542 vs FSRS-4.5's 0.5) has a heavier long-term tail.
        assert!(retrievability_fsrs6(300.0, 3.0) > retrievability(300.0, 3.0));
    }

    #[test]
    fn fsrs6_same_day_and_spaced_stability() {
        let p = Fsrs6Params::default();
        let s0 = 4.0;
        let good_same_day = fsrs6_same_day_stability(s0, 3, p);
        let easy_same_day = fsrs6_same_day_stability(s0, 4, p);
        let again_same_day = fsrs6_same_day_stability(s0, 1, p);
        assert!(good_same_day >= s0, "{good_same_day}");
        assert!(
            easy_same_day > good_same_day,
            "{easy_same_day} <= {good_same_day}"
        );
        assert!(again_same_day < s0, "{again_same_day}");

        // Spaced recall boosts stability more when recalled at lower retrievability.
        let early = fsrs6_next_stability(s0, 1.5, 3, p);
        let late = fsrs6_next_stability(s0, 8.0, 3, p);
        assert!(late > early && early > s0, "early={early} late={late}");
        let lapsed = fsrs6_next_stability(s0, 8.0, 1, p);
        assert!(lapsed < s0, "lapsed={lapsed}");
    }

    #[test]
    fn evergreen_is_one() {
        assert_eq!(temporal_decay("global", 400.0, Some(7.0)), 1.0);
    }

    #[test]
    fn half_life_halves() {
        let d = temporal_decay("session", 7.0, Some(7.0));
        assert!((d - 0.5).abs() < 1e-9);
    }
}
