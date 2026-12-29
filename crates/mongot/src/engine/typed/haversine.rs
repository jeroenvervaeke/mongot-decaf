//! Lucene's `SloppyMath`: the haversine distance on table-driven `cos` and `asin`, ported bit
//! for bit so that distances, and the scores made of them, equal the reference's.

#![expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::as_conversions,
    reason = "Java's casts between doubles and small non-negative table indexes"
)]

use std::f64::consts::PI;
use std::sync::LazyLock;

/// A value that orders pairs of points, given in degrees, as their distance does.
pub fn haversin_sort_key(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let (x1, x2) = (lat1.to_radians(), lat2.to_radians());
    let h1 = 1.0 - cos(x1 - x2);
    let h2 = 1.0 - cos((lon1 - lon2).to_radians());
    let h = h1 + cos(x1) * cos(x2) * h2;
    f64::from_bits(h.to_bits() & 0xFFFF_FFFF_FFFF_FFF8)
}

/// The smallest sort key whose distance is over `radius` meters, or the one whose distance is
/// the radius (`GeoUtils.distanceQuerySortKey`).
pub fn distance_sort_key(radius: f64) -> f64 {
    if radius >= meters(f64::MAX) {
        return meters(f64::MAX);
    }
    let (mut low, mut high) = (0_u64, f64::MAX.to_bits());
    while low <= high {
        let middle = u64::midpoint(low, high);
        let distance = meters(f64::from_bits(middle));
        if distance == radius {
            return f64::from_bits(middle);
        } else if distance > radius {
            high = middle - 1;
        } else {
            low = middle + 1;
        }
    }
    f64::from_bits(low)
}

/// The distance in meters of a sort key.
pub fn meters(sort_key: f64) -> f64 {
    const EARTH_RADIUS: f64 = 6_371_008.771_4;
    EARTH_RADIUS * 2.0 * asin((sort_key * 0.5).sqrt().min(1.0))
}

const COS_TABLE: usize = (1 << 11) + 1;
const COS_STEP_HIGH: f64 = 4.0 * f64::from_bits(0x3FF9_21FB_5440_0000) / 2048.0;
const COS_STEP_LOW: f64 = 4.0 * f64::from_bits(0x3DD0_B461_1A62_6331) / 2048.0;
const ASIN_TABLE: usize = (1 << 13) + 1;

struct Tables {
    /// The sine and cosine at each step of a turn.
    turn: Vec<(f64, f64)>,
    /// The largest argument the arcsine table covers, and the argument of each entry.
    asin_max: f64,
    /// The arcsine and its first four derivatives, each divided by the factorial of its order.
    asin: Vec<[f64; 5]>,
}

static TABLES: LazyLock<Tables> = LazyLock::new(|| {
    let turn = (0..COS_TABLE).map(|index| {
        let angle = index as f64 * COS_STEP_HIGH + index as f64 * COS_STEP_LOW;
        // Exact zeros at the multiples of a quarter turn.
        let sin = if index % 1024 == 0 { 0.0 } else { libm::sin(angle) };
        let cos = if index % 1024 == 512 { 0.0 } else { libm::cos(angle) };
        (sin, cos)
    });
    let asin_max = libm::sin(73.0_f64.to_radians());
    let asin = (0..ASIN_TABLE).map(|index| {
        let x = index as f64 * (asin_max / 8192.0);
        let inverse = 1.0 / (1.0 - x * x);
        let root = inverse.sqrt();
        let (power3, power5) = (root * inverse, root * inverse * inverse);
        let third = ((1.0 + 2.0 * x * x) * power5) * (1.0 / 6.0);
        let fourth = ((5.0 + 2.0 * x * (2.0 + x * (5.0 - 2.0 * x))) * (power5 * inverse)) * (1.0 / 24.0);
        [libm::asin(x), root, (x * power3) * 0.5, third, fourth]
    });
    Tables { turn: turn.collect(), asin_max, asin: asin.collect() }
});

fn cos(angle: f64) -> f64 {
    let angle = angle.abs();
    let index = (angle * (1.0 / (COS_STEP_HIGH + COS_STEP_LOW)) + 0.5) as usize;
    let delta = (angle - index as f64 * COS_STEP_HIGH) - index as f64 * COS_STEP_LOW;
    let (sin, cos) = TABLES.turn.get(index & (COS_TABLE - 2)).copied().unwrap_or_default();
    cos + delta * (-sin + delta * (-cos * 0.5 + delta * (sin * (1.0 / 6.0) + delta * cos * (1.0 / 24.0))))
}

/// The arcsine of a number from 0 to 1.
fn asin(a: f64) -> f64 {
    const HIGH: f64 = f64::from_bits(0x3FF9_21FB_5444_2D18);
    const LOW: f64 = f64::from_bits(0x3C91_A626_3314_5C07);
    const P: [u64; 6] = [
        0x3fc5_5555_5555_5555,
        0xbfd4_d612_03eb_6f7d,
        0x3fc9_c155_0e88_4455,
        0xbfa4_8228_b568_8f3b,
        0x3f49_efe0_7501_b288,
        0x3f02_3de1_0dfd_f709,
    ];
    const Q: [u64; 4] = [0xc003_3a27_1c8a_2d4b, 0x4000_2ae5_9c59_8ac8, 0xbfe6_066c_1b8d_0159, 0x3fb3_b8c5_b12e_9282];
    let tables = &*TABLES;
    if a <= tables.asin_max {
        let step = tables.asin_max / 8192.0;
        let index = (a * (1.0 / step) + 0.5) as usize;
        let delta = a - index as f64 * step;
        let [value, first, second, third, fourth] = tables.asin.get(index).copied().unwrap_or_default();
        value + delta * (first + delta * (second + delta * (third + delta * fourth)))
    } else if a < 1.0 {
        // Horner's rule from the highest coefficient down, as fdlibm writes it.
        let horner = |coefficients: &[u64], t: f64| coefficients.iter().rev().fold(0.0, |sum, bits| f64::from_bits(*bits) + t * sum);
        let t = (1.0 - a) * 0.5;
        let (p, q) = (t * horner(&P, t), 1.0 + t * horner(&Q, t));
        let s = t.sqrt();
        let z = s + s * (p / q);
        HIGH - ((z + z) - LOW)
    } else {
        PI / 2.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The cases and the tolerance of Lucene's `TestSloppyMath.testHaversin`.
    #[rstest::rstest]
    #[case((40.7143528, -74.0059731, 40.759011, -73.9844722), 5_285.89)]
    #[case((40.7143528, -74.0059731, 40.718266, -74.007819), 462.10)]
    #[case((40.7143528, -74.0059731, 40.7051157, -74.0088305), 1_054.98)]
    #[case((40.7143528, -74.0059731, 40.65, -73.95), 8_572.12)]
    fn distances_are_those_of_the_reference(#[case] (lat1, lon1, lat2, lon2): (f64, f64, f64, f64), #[case] meters: f64) {
        assert!((super::meters(haversin_sort_key(lat1, lon1, lat2, lon2)) - meters).abs() < 10.0);
    }

    #[test]
    fn the_sort_key_of_a_radius_is_the_first_whose_distance_reaches_it() {
        let key = distance_sort_key(100_000.0);
        assert!(meters(key) >= 100_000.0 && meters(f64::from_bits(key.to_bits() - 1)) < 100_000.0);
    }
}
