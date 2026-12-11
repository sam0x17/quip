//! OKLab and OKHSL conversions follow the upstream port of Björn Ottosson's
//! color picker reference implementation.
//!
//! Copyright (c) 2021 Björn Ottosson
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in
//! all copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.

use super::Rgb;

const RGB_TO_LMS: Matrix = [
    [0.4122214694707629, 0.5363325372617349, 0.0514459932675022],
    [0.2119034958178251, 0.6806995506452344, 0.1073969535369405],
    [0.0883024591900564, 0.2817188391361215, 0.6299787016738222],
];
const LMS_TO_LAB: Matrix = [
    [0.210454268309314, 0.793617774702305, -0.0040720430116193],
    [1.9779985324311684, -2.42859224204858, 0.450593709617411],
    [0.0259040424655478, 0.7827717124575296, -0.8086757549230774],
];
const LAB_TO_LMS: Matrix = [
    [1.0, 0.3963377773761749, 0.2158037573099136],
    [1.0, -0.1055613458156586, -0.0638541728258133],
    [1.0, -0.0894841775298119, -1.2914855480194092],
];
const LMS_TO_RGB: Matrix = [
    [
        4.076_741_636_075_958,
        -3.307_711_539_258_063,
        0.2309699031821043,
    ],
    [
        -1.2684379732850315,
        2.609_757_349_287_688,
        -0.341319376002657,
    ],
    [-0.0041960761386756, -0.7034186179359362, 1.7076146940746117],
];

const SATURATION_FIT: [([f64; 2], [f64; 5]); 3] = [
    (
        [-1.8817031, -0.80936501],
        [1.19086277, 1.76576728, 0.59662641, 0.75515197, 0.56771245],
    ),
    (
        [1.8144408, -1.19445267],
        [0.73956515, -0.45954404, 0.08285427, 0.12541073, -0.14503204],
    ),
    (
        [0.13110758, 1.81333971],
        [1.35733652, -0.00915799, -1.1513021, -0.50559606, 0.00692167],
    ),
];
const TOE_K1: f64 = 0.206;
const TOE_K2: f64 = 0.03;
const TOE_K3: f64 = (1.0 + TOE_K1) / (1.0 + TOE_K2);
type Vector = [f64; 3];
type Matrix = [Vector; 3];

fn dot([x, y, z]: Vector, [a, b, c]: Vector) -> f64 {
    x * a + y * b + z * c
}

pub(super) fn linearize(value: u8) -> f64 {
    let value = f64::from(value) / 255.0;
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

pub(super) fn to_lab(rgb: Rgb) -> Vector {
    let linear = rgb.map(linearize);
    let lms = RGB_TO_LMS.map(|row| dot(row, linear).cbrt());
    LMS_TO_LAB.map(|row| dot(row, lms))
}

fn to_linear_rgb(lab: Vector) -> Vector {
    let lms = LAB_TO_LMS.map(|row| dot(row, lab).powi(3));
    LMS_TO_RGB.map(|row| dot(row, lms))
}

fn encode(linear: Vector) -> Rgb {
    linear.map(|value| {
        let value = if value > 0.0031308 {
            1.055 * value.powf(1.0 / 2.4) - 0.055
        } else {
            12.92 * value
        };
        (value.clamp(0.0, 1.0) * 255.0).round() as u8
    })
}

pub(super) fn hsl_lightness(l: f64) -> f64 {
    let offset = TOE_K3 * l - TOE_K1;
    0.5 * (offset + (offset.powi(2) + 4.0 * TOE_K2 * TOE_K3 * l).sqrt())
}

fn lms_slopes(a: f64, b: f64) -> Vector {
    LAB_TO_LMS.map(|[_, x, y]| x * a + y * b)
}

fn derivatives(base: Vector, slopes: Vector) -> [Vector; 3] {
    [
        base.map(|value| value.powi(3)),
        core::array::from_fn(|i| 3.0 * slopes[i] * base[i].powi(2)),
        core::array::from_fn(|i| 6.0 * slopes[i].powi(2) * base[i]),
    ]
}

fn cusp(a: f64, b: f64) -> (f64, f64) {
    let channel = SATURATION_FIT
        .iter()
        .position(|([x, y], _)| x * a + y * b > 1.0)
        .unwrap_or(2);
    let [k0, k1, k2, k3, k4] = SATURATION_FIT[channel].1;
    let saturation = k0 + k1 * a + k2 * b + k3 * a * a + k4 * a * b;
    let slopes = lms_slopes(a, b);
    let base = slopes.map(|slope| 1.0 + saturation * slope);
    let [f, first, second] = derivatives(base, slopes).map(|v| dot(LMS_TO_RGB[channel], v));
    let saturation = saturation - f * first / (first * first - 0.5 * f * second);
    let peak = to_linear_rgb([1.0, saturation * a, saturation * b]);
    let lightness = peak.into_iter().fold(0.0, f64::max).recip().cbrt();
    (lightness, lightness * saturation)
}

fn max_chroma(l: f64, a: f64, b: f64, (cusp_l, cusp_c): (f64, f64)) -> f64 {
    if l <= cusp_l {
        return cusp_c * l / cusp_l;
    }
    let triangle = cusp_c * (l - 1.0) / (cusp_l - 1.0);
    let slopes = lms_slopes(a, b);
    let base = slopes.map(|slope| l + triangle * slope);
    let derivatives = derivatives(base, slopes);
    let step = LMS_TO_RGB.into_iter().fold(f64::MAX, |min, weights| {
        let [value, first, second] = derivatives.map(|v| dot(weights, v));
        let f = value - 1.0;
        let u = first / (first * first - 0.5 * f * second);
        if u >= 0.0 { min.min(-f * u) } else { min }
    });
    triangle + step
}

fn chroma_stops(l: f64, a: f64, b: f64) -> (f64, f64, f64) {
    let peak = cusp(a, b);
    let max = max_chroma(l, a, b, peak);
    let scale = max / (l * peak.1 / peak.0).min((1.0 - l) * peak.1 / (1.0 - peak.0));
    let mid_s = 0.11516993
        + 1.0
            / (7.4477897
                + 4.1590124 * b
                + a * (-2.19557347
                    + 1.75198401 * b
                    + a * (-2.13704948 - 10.02301043 * b
                        + a * (-4.24894561 + 5.38770819 * b + 4.69891013 * a))));
    let mid_t = 0.11239642
        + 1.0
            / (1.6132032 - 0.68124379 * b
                + a * (0.40370612
                    + 0.90148123 * b
                    + a * (-0.27087943
                        + 0.6122399 * b
                        + a * (0.00299215 - 0.45399568 * b - 0.14661872 * a))));
    let mid = 0.9
        * scale
        * (1.0 / ((l * mid_s).powi(4).recip() + ((1.0 - l) * mid_t).powi(4).recip()))
            .sqrt()
            .sqrt();
    let zero = (1.0 / ((l * 0.4).powi(2).recip() + ((1.0 - l) * 0.8).powi(2).recip())).sqrt();
    (zero, mid, max)
}

pub(super) fn from_hsl(hue: f64, saturation: f64, lightness: f64) -> Rgb {
    hsl_at(|| hue.to_radians().sin_cos(), saturation, lightness)
}

/// The upstream `okhslColor` for theme files: the hue wraps into 0-360 degrees and is
/// converted exactly as upstream converts it, so the rounded channels match.
pub(crate) fn okhsl(hue: f64, saturation: f64, lightness: f64) -> Rgb {
    let hue = ((hue % 360.0) + 360.0) % 360.0;
    hsl_at(
        || (std::f64::consts::TAU * hue / 360.0).sin_cos(),
        saturation,
        lightness,
    )
}

fn hsl_at(direction: impl FnOnce() -> (f64, f64), saturation: f64, lightness: f64) -> Rgb {
    let l = (lightness * lightness + TOE_K1 * lightness) / (TOE_K3 * (lightness + TOE_K2));
    if l <= 0.0 || l >= 1.0 || saturation <= 0.0 {
        return encode(to_linear_rgb([l, 0.0, 0.0]));
    }
    let (b, a) = direction();
    let (zero, mid, max) = chroma_stops(l, a, b);
    let (start, t, k1, limit) = if saturation < 0.8 {
        (0.0, 1.25 * saturation, 0.8 * zero, mid)
    } else {
        (
            mid,
            5.0 * (saturation - 0.8),
            0.2 * mid.powi(2) * 1.25 * 1.25 / zero,
            max - mid,
        )
    };
    let chroma = start + t * k1 / (1.0 - (1.0 - k1 / limit) * t);
    encode(to_linear_rgb([l, chroma * a, chroma * b]))
}

pub(super) fn to_hsl(rgb: Rgb) -> Vector {
    let [l, a, b] = to_lab(rgb);
    let chroma = a.hypot(b);
    let lightness = hsl_lightness(l);
    if chroma < 1e-9 || lightness <= 0.0 || lightness >= 1.0 {
        return [0.0, 0.0, lightness];
    }
    let hue = b.atan2(a).to_degrees().rem_euclid(360.0);
    let (zero, mid, max) = chroma_stops(l, a / chroma, b / chroma);
    let (start, span, offset, k1, limit) = if chroma < mid {
        (0.0, 0.8, chroma, 0.8 * zero, mid)
    } else {
        (
            0.8,
            0.2,
            chroma - mid,
            0.2 * mid.powi(2) * 1.25 * 1.25 / zero,
            max - mid,
        )
    };
    let saturation = start + span * offset / (k1 + (1.0 - k1 / limit) * offset);
    [hue, saturation.clamp(0.0, 1.0), lightness]
}

pub(super) fn from_lch(l: f64, chroma: f64, hue: f64) -> Rgb {
    lch_at(l, chroma, hue.to_radians().sin_cos())
}

/// Half a turn in radians: `TAU / 2` is exact, so this equals the f64 half-turn constant.
const HALF_TURN: f64 = std::f64::consts::TAU / 2.0;

/// The upstream `oklchColor` for theme files, with its hue wrap and degree conversion.
pub(crate) fn oklch(l: f64, chroma: f64, hue: f64) -> Rgb {
    let hue = ((hue % 360.0) + 360.0) % 360.0;
    lch_at(l, chroma, (hue * HALF_TURN / 180.0).sin_cos())
}

/// OKLab lightness of an sRGB color, as the upstream `colorToOklch` reports it.
pub(crate) fn lightness(rgb: Rgb) -> f64 {
    to_lab(rgb)[0]
}

fn lch_at(l: f64, chroma: f64, (b, a): (f64, f64)) -> Rgb {
    let at = |c| to_linear_rgb([l, c * a, c * b]);
    let in_gamut = |rgb: Vector| rgb.into_iter().all(|v| (-1e-7..=1.0000001).contains(&v));
    let direct = at(chroma);
    if in_gamut(direct) {
        return encode(direct);
    }
    let mut low = 0.0;
    let mut high = chroma;
    let mut rgb = at(0.0);
    for _ in 0..20 {
        let middle = (low + high) / 2.0;
        let candidate = at(middle);
        if in_gamut(candidate) {
            low = middle;
            rgb = candidate;
        } else {
            high = middle;
        }
    }
    encode(rgb)
}
