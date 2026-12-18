use std::fmt;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

const SIDE: usize = 16;
const CELLS: usize = SIDE * SIDE;
const WIDE: usize = 32;
const TALL: usize = 48;
const FINE: usize = WIDE * TALL;
const PACKED: usize = FINE / 4;
const BYTES: usize = CELLS + PACKED;
const MAX_SIDE: usize = 4000;
const FLAT: f32 = 2.0;
const DEAD: f32 = 2.0;
const BORDER: usize = 2;
const BANDS: usize = 6;
const AGREEING: usize = 3;
const COARSE: f32 = 0.06;
const DETAIL: f32 = 0.45;
const ALIGNED_COARSE: f32 = 0.06;
const ALIGNED_DETAIL: f32 = 0.5;
const ALIGN_BELOW: f32 = 0.5;
const SCALES: [f32; 5] = [0.9, 0.95, 1.0, 1.05, 1.1];
const NUDGES: [f32; 5] = [-1.0, -0.5, 0.0, 0.5, 1.0];
const SHIFTS: [f32; 5] = [-2.0, -1.0, 0.0, 1.0, 2.0];

#[derive(Clone, PartialEq, Eq)]
pub struct Print {
    coarse: [u8; CELLS],
    fine: [u8; PACKED],
}

impl fmt::Debug for Print {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Print({})", &self.hex()[..16])
    }
}

impl Print {
    pub fn of_jpeg(bytes: &[u8]) -> Option<Self> {
        let (width, height, rgb) = decode(bytes)?;
        Self::of_rgb(width, height, &rgb)
    }

    pub fn of_rgb(width: usize, height: usize, rgb: &[u8]) -> Option<Self> {
        if width < WIDE || height < TALL || rgb.len() != width * height * 3 {
            return None;
        }
        let mut coarse = [(0u64, 0u64); CELLS];
        let mut fine = vec![(0u64, 0u64); FINE];
        for (y, row) in rgb.chunks_exact(width * 3).enumerate() {
            let (cy, fy) = (y * SIDE / height, y * TALL / height);
            for (x, pixel) in row.as_chunks::<3>().0.iter().enumerate() {
                let luma =
                    77 * u64::from(pixel[0]) + 150 * u64::from(pixel[1]) + 29 * u64::from(pixel[2]);
                let cell = &mut coarse[cy * SIDE + x * SIDE / width];
                cell.0 += luma;
                cell.1 += 1;
                let cell = &mut fine[fy * WIDE + x * WIDE / width];
                cell.0 += luma;
                cell.1 += 1;
            }
        }
        let mean = |(sum, count): (u64, u64)| sum as f32 / count.max(1) as f32 / 256.0;
        let mut print = Self {
            coarse: [0; CELLS],
            fine: [0; PACKED],
        };
        for (value, cell) in print.coarse.iter_mut().zip(coarse) {
            *value = mean(cell).round().clamp(0.0, 255.0) as u8;
        }
        let grid: Vec<f32> = fine.into_iter().map(mean).collect();
        for y in 0..TALL {
            for x in 0..WIDE {
                let (mut sum, mut count) = (0.0, 0.0);
                for near_y in y.saturating_sub(1)..=(y + 1).min(TALL - 1) {
                    for near_x in x.saturating_sub(1)..=(x + 1).min(WIDE - 1) {
                        sum += grid[near_y * WIDE + near_x];
                        count += 1.0;
                    }
                }
                let at = y * WIDE + x;
                let residual = grid[at] - sum / count;
                let code = if residual > DEAD {
                    1
                } else if residual < -DEAD {
                    2
                } else {
                    0
                };
                print.fine[at / 4] |= code << (2 * (at % 4));
            }
        }
        Some(print)
    }

    pub fn distance(&self, other: &Self) -> f32 {
        let coarse = self.coarse_distance(other);
        let (mine, theirs) = (self.ternary(), other.ternary());
        let plain = both_ways(&mine, &theirs, |a, b| detail(a, b, &[1.0], &SHIFTS[1..4]));
        let distance = (coarse / COARSE).min(plain / DETAIL);
        if coarse > ALIGN_BELOW {
            return distance;
        }
        let forward = 1.0 - aligned(&self.coarse, &other.coarse);
        if forward > ALIGNED_COARSE {
            return distance;
        }
        let aligned = forward.max(1.0 - aligned(&other.coarse, &self.coarse)) / ALIGNED_COARSE;
        if aligned > 1.0 || aligned >= distance {
            return distance;
        }
        let detail = both_ways(&mine, &theirs, |a, b| detail(a, b, &SCALES, &SHIFTS));
        distance.min(aligned.max(detail / ALIGNED_DETAIL))
    }

    pub fn alike(distance: f32) -> bool {
        distance <= 1.0
    }

    fn coarse_distance(&self, other: &Self) -> f32 {
        let (Some(a), Some(b)) = (normalized(&self.coarse), normalized(&other.coarse)) else {
            return 1.0;
        };
        let dot: f32 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
        1.0 - dot / CELLS as f32
    }

    fn ternary(&self) -> [i8; FINE] {
        let mut out = [0; FINE];
        for (at, value) in out.iter_mut().enumerate() {
            *value = match (self.fine[at / 4] >> (2 * (at % 4))) & 3 {
                1 => 1,
                2 => -1,
                _ => 0,
            };
        }
        out
    }

    fn hex(&self) -> String {
        self.coarse
            .iter()
            .chain(&self.fine)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn from_hex(text: &str) -> Option<Self> {
        if text.len() != 2 * BYTES || !text.is_ascii() {
            return None;
        }
        let bytes: Vec<u8> = (0..BYTES)
            .map(|at| u8::from_str_radix(&text[2 * at..2 * at + 2], 16).ok())
            .collect::<Option<_>>()?;
        let mut print = Self {
            coarse: [0; CELLS],
            fine: [0; PACKED],
        };
        print.coarse.copy_from_slice(&bytes[..CELLS]);
        print.fine.copy_from_slice(&bytes[CELLS..]);
        Some(print)
    }
}

fn both_ways(
    a: &[i8; FINE],
    b: &[i8; FINE],
    measure: impl Fn(&[i8; FINE], &[i8; FINE]) -> f32,
) -> f32 {
    measure(a, b).max(measure(b, a))
}

fn detail(a: &[i8; FINE], b: &[i8; FINE], scales: &[f32], shifts: &[f32]) -> f32 {
    let mut best = -1.0f32;
    for &scale_x in scales {
        for &shift_x in shifts {
            let columns: [Option<usize>; WIDE] = mapping(scale_x, shift_x);
            for &scale_y in scales {
                for &shift_y in shifts {
                    let rows: [Option<usize>; TALL] = mapping(scale_y, shift_y);
                    best = best.max(agreement(a, b, &columns, &rows));
                }
            }
        }
    }
    1.0 - best
}

fn mapping<const N: usize>(scale: f32, shift: f32) -> [Option<usize>; N] {
    let centre = (N as f32 - 1.0) / 2.0;
    std::array::from_fn(|at| {
        let mapped = (centre + (at as f32 - centre) * scale + shift).round();
        (mapped >= 0.0 && mapped < N as f32).then_some(mapped as usize)
    })
}

fn agreement(
    a: &[i8; FINE],
    b: &[i8; FINE],
    columns: &[Option<usize>; WIDE],
    rows: &[Option<usize>; TALL],
) -> f32 {
    let height = TALL - 2 * BORDER;
    let lively = (height / BANDS) * (WIDE - 2 * BORDER) * 3 / 20;
    let mut scores = [-1.0f32; BANDS];
    for (band, score) in scores.iter_mut().enumerate() {
        let (mut both, mut left, mut right) = (0i32, 0usize, 0usize);
        for y in BORDER + band * height / BANDS..BORDER + (band + 1) * height / BANDS {
            let Some(theirs_y) = rows[y] else {
                continue;
            };
            for x in BORDER..WIDE - BORDER {
                let Some(theirs_x) = columns[x] else {
                    continue;
                };
                let mine = a[y * WIDE + x];
                let theirs = b[theirs_y * WIDE + theirs_x];
                both += i32::from(mine * theirs);
                left += usize::from(mine != 0);
                right += usize::from(theirs != 0);
            }
        }
        if left >= lively && right >= lively {
            *score = both as f32 / ((left * right) as f32).sqrt();
        }
    }
    scores.sort_by(|x, y| y.total_cmp(x));
    scores[AGREEING - 1]
}

fn aligned(a: &[u8; CELLS], b: &[u8; CELLS]) -> f32 {
    let mut best = -1.0f32;
    for &scale_x in &SCALES {
        for &shift_x in &NUDGES {
            let across: [[f32; SIDE - 2]; SIDE] = std::array::from_fn(|row| {
                sampling(scale_x, shift_x).map(|(low, high, part)| {
                    let (low, high) = (b[row * SIDE + low], b[row * SIDE + high]);
                    f32::from(low) + (f32::from(high) - f32::from(low)) * part
                })
            });
            for &scale_y in &SCALES {
                for &shift_y in &NUDGES {
                    best = best.max(correlation(a, &across, &sampling(scale_y, shift_y)));
                }
            }
        }
    }
    best
}

fn sampling(scale: f32, shift: f32) -> [(usize, usize, f32); SIDE - 2] {
    let centre = (SIDE as f32 - 1.0) / 2.0;
    std::array::from_fn(|at| {
        let position =
            (centre + ((at + 1) as f32 - centre) * scale + shift).clamp(0.0, (SIDE - 1) as f32);
        let low = position.floor() as usize;
        (low, (low + 1).min(SIDE - 1), position - low as f32)
    })
}

fn correlation(
    a: &[u8; CELLS],
    across: &[[f32; SIDE - 2]; SIDE],
    rows: &[(usize, usize, f32); SIDE - 2],
) -> f32 {
    let (mut sa, mut sb, mut saa, mut sbb, mut sab) = (0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for (y, &(top, bottom, down)) in rows.iter().enumerate() {
        for (x, (upper, lower)) in across[top].iter().zip(&across[bottom]).enumerate() {
            let theirs = upper + (lower - upper) * down;
            let mine = f32::from(a[(y + 1) * SIDE + x + 1]);
            sa += mine;
            sb += theirs;
            saa += mine * mine;
            sbb += theirs * theirs;
            sab += mine * theirs;
        }
    }
    let n = ((SIDE - 2) * (SIDE - 2)) as f32;
    let (mean_a, mean_b) = (sa / n, sb / n);
    let (var_a, var_b) = (saa / n - mean_a * mean_a, sbb / n - mean_b * mean_b);
    if var_a < FLAT * FLAT || var_b < FLAT * FLAT {
        return -1.0;
    }
    (sab / n - mean_a * mean_b) / (var_a * var_b).sqrt()
}

fn normalized(luma: &[u8; CELLS]) -> Option<[f32; CELLS]> {
    let mean = luma.iter().map(|value| f32::from(*value)).sum::<f32>() / CELLS as f32;
    let spread = (luma
        .iter()
        .map(|value| (f32::from(*value) - mean).powi(2))
        .sum::<f32>()
        / CELLS as f32)
        .sqrt();
    if spread < FLAT {
        return None;
    }
    let mut out = [0.0; CELLS];
    for (slot, value) in out.iter_mut().zip(luma) {
        *slot = (f32::from(*value) - mean) / spread;
    }
    Some(out)
}

fn decode(bytes: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    let options = DecoderOptions::default()
        .set_max_width(MAX_SIDE)
        .set_max_height(MAX_SIDE)
        .jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.decode_headers().ok()?;
    let info = decoder.info()?;
    if decoder.output_colorspace() != Some(ColorSpace::RGB) {
        return None;
    }
    let rgb = decoder.decode().ok()?;
    Some((usize::from(info.width), usize::from(info.height), rgb))
}

impl Serialize for Print {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.hex())
    }
}

impl<'de> Deserialize<'de> for Print {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::from_hex(&text).ok_or_else(|| D::Error::custom("not a poster fingerprint"))
    }
}

#[cfg(test)]
pub(crate) fn painted(seed: u64, width: usize, height: usize) -> Vec<u8> {
    let mut state = seed;
    let mut next = move || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 40) as f32 / (1u64 << 24) as f32
    };
    let shapes: Vec<[f32; 7]> = (0..24)
        .map(|_| {
            [
                next(),
                next(),
                0.02 + next() * 0.2,
                0.02 + next() * 0.2,
                next() * 255.0,
                next() * 255.0,
                next() * 255.0,
            ]
        })
        .collect();
    let top = [next() * 255.0, next() * 255.0, next() * 255.0];
    let mut rgb = Vec::with_capacity(width * height * 3);
    for y in 0..height {
        for x in 0..width {
            let u = (x as f32 + 0.5) / width as f32;
            let v = (y as f32 + 0.5) / height as f32;
            let mut colour = top.map(|channel| channel * (1.0 - v));
            for shape in &shapes {
                if (u - shape[0]).abs() < shape[2] && (v - shape[1]).abs() < shape[3] {
                    colour = [shape[4], shape[5], shape[6]];
                }
            }
            rgb.extend(colour.map(|channel| channel as u8));
        }
    }
    rgb
}

#[cfg(test)]
mod tests {
    use super::{Print, painted};

    fn print(seed: u64, width: usize, height: usize) -> Print {
        Print::of_rgb(width, height, &painted(seed, width, height)).expect("print")
    }

    #[test]
    fn the_same_picture_scaled_squeezed_cropped_or_recompressed_looks_alike_and_another_does_not() {
        let original = print(7, 500, 750);
        let mut noisy = painted(7, 500, 750);
        for (at, value) in noisy.iter_mut().enumerate() {
            let jitter = (at.wrapping_mul(2_654_435_761) >> 7) % 9;
            *value = (*value & !3).saturating_add(jitter as u8).saturating_sub(4);
        }
        let recompressed = Print::of_rgb(500, 750, &noisy).expect("print");
        let wider = painted(7, 550, 825);
        let cropped: Vec<u8> = wider
            .as_chunks::<{ 550 * 3 }>()
            .0
            .iter()
            .skip(37)
            .take(750)
            .flat_map(|row| &row[25 * 3..525 * 3])
            .copied()
            .collect();
        let cropped = Print::of_rgb(500, 750, &cropped).expect("print");
        for copy in [
            print(7, 340, 500),
            print(7, 400, 570),
            print(7, 1000, 1500),
            recompressed,
            cropped,
        ] {
            let distance = original.distance(&copy);
            assert!(Print::alike(distance), "{distance}");
            assert!(Print::alike(copy.distance(&original)));
        }
        for seed in [8, 9, 10] {
            let distance = original.distance(&print(seed, 500, 750));
            assert!(!Print::alike(distance), "{seed}: {distance}");
        }
        assert_eq!(Print::of_rgb(4, 6, &[40; 4 * 6 * 3]), None);
        let flat = Print::of_rgb(64, 96, &[40; 64 * 96 * 3]).expect("print");
        assert!(!Print::alike(flat.distance(&flat)));
        let stored: Print =
            serde_json::from_value(serde_json::to_value(&original).expect("json")).expect("parse");
        assert_eq!(stored, original);
    }
}
