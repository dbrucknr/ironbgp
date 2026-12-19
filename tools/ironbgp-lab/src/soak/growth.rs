//! Whether a quantity grows between similar phases.
//!
//! Each cycle gives one value per phase kind, taken in the same state of the
//! table. The first quarter of the cycles (at least one) is warm-up: it is
//! reported and not judged. Of the rest:
//!
//! 1. **Growth**: the median of the last third against the median of the
//!    first third. The medians keep one odd cycle from deciding.
//! 2. **Trend**: a leak too slow to pass that limit within the run still
//!    rises in almost every cycle. When the judged cycles span at least
//!    [`TREND_HOURS`] and number at least [`TREND_CYCLES`], a rise that is
//!    significant (Mann-Kendall, one-sided 1%) is projected at its median
//!    slope (Theil-Sen) over the declared operating time and must stay
//!    within the memory budget.
//!
//! So warm-up is not counted as a leak, and a leak that lasts is in the
//! judged part whatever its pace. A shorter run cannot judge the trend, since
//! projecting minutes over weeks multiplies noise; it says so.

use serde::Serialize;

/// Fewest judged cycles: below it there is no result, which is a failure.
pub const JUDGED_CYCLES: usize = 4;
pub const TREND_CYCLES: usize = 10;
pub const TREND_HOURS: f64 = 6.0;
/// The standard normal's 99th percentile.
const Z_99: f64 = 2.326;

/// One cycle's value: when, and how much.
pub type Point = (f64, f64);

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Growth {
    pub warm_up: usize,
    pub judged: usize,
    /// Median of the first and of the last third of the judged cycles.
    pub first: f64,
    pub last: f64,
    pub growth: f64,
    pub growth_pct: f64,
    pub trend: Trend,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "trend", rename_all = "snake_case")]
pub enum Trend {
    /// Too short or too few cycles to project.
    NotJudged { hours: f64 },
    /// No significant rise.
    None,
    /// A significant rise, per day, at the median slope.
    Rising { per_day: f64 },
}

/// The middle value; the mean of the two middle ones for an even count.
#[must_use]
pub fn median(values: &[f64]) -> Option<f64> {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    let n = v.len();
    match n {
        0 => None,
        _ if n % 2 == 1 => Some(v[n / 2]),
        _ => Some(f64::midpoint(v[n / 2 - 1], v[n / 2])),
    }
}

/// The median of the slopes between every two points (Theil-Sen).
#[must_use]
pub fn slope(points: &[Point]) -> Option<f64> {
    let mut s = Vec::new();
    for (i, a) in points.iter().enumerate() {
        for b in &points[i + 1..] {
            if b.0 > a.0 {
                s.push((b.1 - a.1) / (b.0 - a.0));
            }
        }
    }
    median(&s)
}

/// The Mann-Kendall statistic as a standard normal value: pairs that rise
/// less pairs that fall, corrected for continuity. Tied values are not
/// corrected for, which only makes a rise harder to claim.
#[allow(clippy::cast_precision_loss)]
#[must_use]
pub fn mann_kendall(points: &[Point]) -> f64 {
    let mut s = 0i64;
    for (i, a) in points.iter().enumerate() {
        for b in &points[i + 1..] {
            s += match b.1.total_cmp(&a.1) {
                std::cmp::Ordering::Greater => 1,
                std::cmp::Ordering::Less => -1,
                std::cmp::Ordering::Equal => 0,
            };
        }
    }
    let n = points.len() as f64;
    let var = n * (n - 1.0) * (2.0 * n + 5.0) / 18.0;
    if s == 0 || var <= 0.0 {
        0.0
    } else {
        (s - s.signum()) as f64 / var.sqrt()
    }
}

/// Judges one value per cycle, in order.
///
/// # Errors
///
/// When too few cycles are left after warm-up.
pub fn growth(points: &[Point]) -> Result<Growth, String> {
    let warm_up = points.len().div_ceil(4).max(1);
    let judged = points.get(warm_up..).unwrap_or(&[]);
    if judged.len() < JUDGED_CYCLES {
        return Err(format!(
            "{} cycle(s), {warm_up} of them warm-up: {} left, {JUDGED_CYCLES} needed",
            points.len(),
            judged.len()
        ));
    }
    let third = (judged.len() / 3).max(1);
    let values: Vec<f64> = judged.iter().map(|p| p.1).collect();
    let first = median(&values[..third]).ok_or("no value")?;
    let last = median(&values[values.len() - third..]).ok_or("no value")?;
    let hours = (judged[judged.len() - 1].0 - judged[0].0) / 3600.0;
    let trend = if judged.len() < TREND_CYCLES || hours < TREND_HOURS {
        Trend::NotJudged { hours }
    } else if mann_kendall(judged) > Z_99 {
        Trend::Rising {
            per_day: slope(judged).unwrap_or(0.0) * 86_400.0,
        }
    } else {
        Trend::None
    };
    Ok(Growth {
        warm_up,
        judged: judged.len(),
        first,
        last,
        growth: last - first,
        growth_pct: (last - first) / first * 100.0,
        trend,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-3, "{a} is not {b}");
    }

    /// One point an hour.
    fn hourly(v: &[f64]) -> Vec<Point> {
        v.iter()
            .enumerate()
            .map(|(i, v)| (f64::from(u32::try_from(i).unwrap()) * 3600.0, *v))
            .collect()
    }

    #[test]
    fn median_and_slope_by_hand() {
        near(median(&[5.0, 1.0, 3.0]).unwrap(), 3.0);
        near(median(&[4.0, 1.0, 3.0, 2.0]).unwrap(), 2.5);
        assert_eq!(median(&[]), None);
        // Slopes 1 (0 to 1), 4 (0 to 2) and 7 (1 to 2).
        near(slope(&[(0.0, 0.0), (1.0, 1.0), (2.0, 8.0)]).unwrap(), 4.0);
    }

    #[test]
    fn mann_kendall_by_hand() {
        // 1 2 3 4 5: S = 10, var = 5*4*15/18 = 16.667, z = 9/4.0825.
        near(mann_kendall(&hourly(&[1.0, 2.0, 3.0, 4.0, 5.0])), 2.2045);
        // Reversed, and flat.
        near(mann_kendall(&hourly(&[5.0, 4.0, 3.0, 2.0, 1.0])), -2.2045);
        near(mann_kendall(&hourly(&[7.0; 6])), 0.0);
    }

    #[test]
    fn warm_up_is_not_growth() {
        // Eight cycles: two of warm-up (50, 80), then level at 100.
        let g = growth(&hourly(&[
            50.0, 80.0, 100.0, 101.0, 100.0, 99.0, 100.0, 100.0,
        ]))
        .unwrap();
        assert_eq!((g.warm_up, g.judged), (2, 6));
        // Thirds of two: (100+101)/2 and (100+100)/2.
        near(g.first, 100.5);
        near(g.last, 100.0);
        assert!(g.growth_pct < 0.0);
    }

    #[test]
    fn steady_growth_is_found_by_the_limit() {
        // 2 a cycle on 100: judged 104..114; medians 105 and 113.
        let v: Vec<f64> = (0..8).map(|i| 100.0 + 2.0 * f64::from(i)).collect();
        let g = growth(&hourly(&v)).unwrap();
        near(g.first, 105.0);
        near(g.last, 113.0);
        near(g.growth_pct, 7.619);
    }

    #[test]
    fn a_slow_leak_under_the_limit_is_still_a_trend() {
        // 24 hourly cycles rising 0.1 an hour on 100, with a wobble of 0.15
        // every other cycle: under 2% in the day, 2.4 a day for ever.
        let v: Vec<f64> = (0..24)
            .map(|i| 100.0 + 0.1 * f64::from(i) + if i % 2 == 0 { 0.15 } else { 0.0 })
            .collect();
        let g = growth(&hourly(&v)).unwrap();
        assert!(g.growth_pct < 2.0, "{g:?}");
        let Trend::Rising { per_day } = g.trend else {
            panic!("{g:?}")
        };
        near(per_day, 2.4);
    }

    #[test]
    fn noise_is_not_a_trend_and_a_short_run_judges_none() {
        let v: Vec<f64> = (0..24).map(|i| 100.0 + f64::from((i * 7) % 5)).collect();
        assert_eq!(growth(&hourly(&v)).unwrap().trend, Trend::None);
        let short: Vec<Point> = hourly(&(0..24).map(f64::from).collect::<Vec<_>>())
            .into_iter()
            .map(|(t, v)| (t / 60.0, 100.0 + v))
            .collect();
        assert!(matches!(
            growth(&short).unwrap().trend,
            Trend::NotJudged { .. }
        ));
    }

    #[test]
    fn too_few_cycles_give_no_result() {
        assert!(growth(&hourly(&[1.0; 5])).is_err());
        assert!(growth(&[]).is_err());
        assert!(growth(&hourly(&[1.0; 6])).is_ok());
    }
}
