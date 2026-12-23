//! Bjøntegaard delta rate: the average difference in bitrate between two rate/quality curves at
//! equal quality, interpolating log10(bitrate) over quality with monotone piecewise cubics (PCHIP,
//! as the JVET tools do), which unlike the original cubic fit also works with three points.

/// Percent more (positive) or less (negative) bitrate `test` needs than `anchor` for the same
/// quality. Points are `(bitrate, quality)`. `None` when the qualities the curves share span less
/// than `min_span`.
pub fn bd_rate(anchor: &[(f64, f64)], test: &[(f64, f64)], min_span: f64) -> Option<f64> {
    let (a, t) = (Curve::new(anchor)?, Curve::new(test)?);
    let lo = a.x[0].max(t.x[0]);
    let hi = a.x[a.x.len() - 1].min(t.x[t.x.len() - 1]);
    if hi - lo < min_span.max(1e-9) {
        return None;
    }
    let mut knots: Vec<f64> =
        a.x.iter()
            .chain(&t.x)
            .copied()
            .filter(|&q| q > lo && q < hi)
            .chain([lo, hi])
            .collect();
    knots.sort_by(f64::total_cmp);
    // Simpson's rule is exact for the cubic each curve is between two knots.
    let diff = |q| t.at(q) - a.at(q);
    let area: f64 = knots
        .windows(2)
        .map(|w| (w[1] - w[0]) / 6.0 * (diff(w[0]) + 4.0 * diff((w[0] + w[1]) / 2.0) + diff(w[1])))
        .sum();
    Some((10f64.powf(area / (hi - lo)) - 1.0) * 100.0)
}

struct Curve {
    /// Quality, strictly increasing.
    x: Vec<f64>,
    /// log10 of the bitrate.
    y: Vec<f64>,
    slope: Vec<f64>,
}

impl Curve {
    /// Drops the points where more bitrate bought no more quality: a saturated metric.
    fn new(points: &[(f64, f64)]) -> Option<Self> {
        let mut sorted = points.to_vec();
        sorted.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (mut x, mut y) = (Vec::<f64>::new(), Vec::<f64>::new());
        for (rate, quality) in sorted {
            let rate = rate.log10();
            if x.last().is_none_or(|&q| quality > q + 1e-4) && y.last().is_none_or(|&r| rate > r) {
                x.push(quality);
                y.push(rate);
            }
        }
        if x.len() < 2 {
            return None;
        }
        let h: Vec<f64> = x.windows(2).map(|w| w[1] - w[0]).collect();
        let d: Vec<f64> = y
            .windows(2)
            .zip(&h)
            .map(|(w, h)| (w[1] - w[0]) / h)
            .collect();
        let n = x.len();
        let mut slope = vec![d[0]; n];
        if n > 2 {
            // Every secant is positive here, so the sign-change cases of PCHIP do not arise inside.
            for i in 1..n - 1 {
                let (w1, w2) = (2.0 * h[i] + h[i - 1], h[i] + 2.0 * h[i - 1]);
                slope[i] = (w1 + w2) / (w1 / d[i - 1] + w2 / d[i]);
            }
            let end = |h0: f64, h1: f64, d0: f64, d1: f64| {
                (((2.0 * h0 + h1) * d0 - h0 * d1) / (h0 + h1)).max(0.0)
            };
            slope[0] = end(h[0], h[1], d[0], d[1]);
            slope[n - 1] = end(h[n - 2], h[n - 3], d[n - 2], d[n - 3]);
        }
        Some(Self { x, y, slope })
    }

    fn at(&self, q: f64) -> f64 {
        let i = self
            .x
            .partition_point(|&x| x <= q)
            .clamp(1, self.x.len() - 1)
            - 1;
        let h = self.x[i + 1] - self.x[i];
        let s = (q - self.x[i]) / h;
        let (s2, s3) = (s * s, s * s * s);
        (2.0 * s3 - 3.0 * s2 + 1.0) * self.y[i]
            + (s3 - 2.0 * s2 + s) * h * self.slope[i]
            + (-2.0 * s3 + 3.0 * s2) * self.y[i + 1]
            + (s3 - s2) * h * self.slope[i + 1]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANCHOR: [(f64, f64); 4] = [(1000.0, 30.0), (2000.0, 34.0), (4000.0, 37.0), (8e3, 39.0)];

    #[test]
    fn a_uniformly_cheaper_curve() {
        let test = ANCHOR.map(|(r, q)| (r * 0.9, q));
        assert!((bd_rate(&ANCHOR, &test, 1.0).unwrap() + 10.0).abs() < 1e-9);
        assert!((bd_rate(&test, &ANCHOR, 1.0).unwrap() - 100.0 / 9.0).abs() < 1e-9);
        assert!(bd_rate(&ANCHOR, &ANCHOR, 1.0).unwrap().abs() < 1e-9);
    }

    #[test]
    fn a_gap_that_grows_with_quality() {
        // log10(rate) = q/10 against q/10 + (q - 30)/100: the mean gap over 30..40 is 0.05.
        let anchor = [30.0, 35.0, 40.0].map(|q| (10f64.powf(q / 10.0), q));
        let test = [30.0, 35.0, 40.0].map(|q| (10f64.powf(q / 10.0 + (q - 30.0) / 100.0), q));
        let expected = (10f64.powf(0.05) - 1.0) * 100.0;
        assert!((bd_rate(&anchor, &test, 1.0).unwrap() - expected).abs() < 1e-9);
    }

    #[test]
    fn only_the_shared_qualities_count() {
        let test = [(1000.0, 41.0), (2000.0, 45.0)];
        assert_eq!(bd_rate(&ANCHOR, &test, 1.0), None);
    }

    #[test]
    fn saturated_points_are_dropped() {
        let mut anchor = ANCHOR.to_vec();
        anchor.push((16_000.0, 39.0));
        let test = ANCHOR.map(|(r, q)| (r * 2.0, q));
        assert!((bd_rate(&anchor, &test, 1.0).unwrap() - 100.0).abs() < 1e-9);
    }
}
