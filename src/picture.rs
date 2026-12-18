use jpeg_encoder::{ColorType, Encoder};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

pub const MAX_BYTES: usize = 16 << 20;
pub const MAX_SIDE: usize = 6000;
pub const MAX_PIXELS: usize = 24_000_000;

#[derive(Debug, thiserror::Error)]
pub enum PictureError {
    #[error("the picture is {0} bytes, more than the {MAX_BYTES} vetrina reads")]
    Oversized(usize),
    #[error("the picture is {width}x{height} pixels, larger than vetrina reads")]
    Huge { width: usize, height: usize },
    #[error("the picture cannot be decoded: {0}")]
    Decode(String),
    #[error("the picture cannot be encoded: {0}")]
    Encode(String),
}

#[derive(Clone, PartialEq, Eq)]
pub struct Picture {
    width: usize,
    height: usize,
    rgb: Vec<u8>,
}

impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Picture({}x{})", self.width, self.height)
    }
}

impl Picture {
    pub fn blank(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            rgb: vec![0; width * height * 3],
        }
    }

    pub fn from_rgb(width: usize, height: usize, rgb: Vec<u8>) -> Option<Self> {
        (width > 0 && height > 0 && rgb.len() == width * height * 3).then_some(Self {
            width,
            height,
            rgb,
        })
    }

    pub fn decode_jpeg(bytes: &[u8]) -> Result<Self, PictureError> {
        if bytes.len() > MAX_BYTES {
            return Err(PictureError::Oversized(bytes.len()));
        }
        let options = DecoderOptions::default()
            .set_max_width(MAX_SIDE)
            .set_max_height(MAX_SIDE)
            .jpeg_set_out_colorspace(ColorSpace::RGB);
        let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
        decoder
            .decode_headers()
            .map_err(|error| PictureError::Decode(error.to_string()))?;
        let info = decoder
            .info()
            .ok_or_else(|| PictureError::Decode("no image header".into()))?;
        let (width, height) = (usize::from(info.width), usize::from(info.height));
        if width.saturating_mul(height) > MAX_PIXELS {
            return Err(PictureError::Huge { width, height });
        }
        if decoder.output_colorspace() != Some(ColorSpace::RGB) {
            return Err(PictureError::Decode("not convertible to RGB".into()));
        }
        let rgb = decoder
            .decode()
            .map_err(|error| PictureError::Decode(error.to_string()))?;
        Self::from_rgb(width, height, rgb)
            .ok_or_else(|| PictureError::Decode("the decoded size does not match".into()))
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    pub fn rgb(&self) -> &[u8] {
        &self.rgb
    }

    pub fn pixel(&self, x: usize, y: usize) -> [u8; 3] {
        let at = (y * self.width + x) * 3;
        [self.rgb[at], self.rgb[at + 1], self.rgb[at + 2]]
    }

    pub fn cover(&self, width: usize, height: usize) -> Self {
        let (crop_width, crop_height) = if self.width * height > width * self.height {
            (
                (self.height * width).div_ceil(height).min(self.width),
                self.height,
            )
        } else {
            (
                self.width,
                (self.width * height).div_ceil(width).min(self.height),
            )
        };
        self.crop(
            (self.width - crop_width) / 2,
            (self.height - crop_height) / 2,
            crop_width,
            crop_height,
        )
        .resize(width, height)
    }

    pub fn crop(&self, x: usize, y: usize, width: usize, height: usize) -> Self {
        let width = width.min(self.width.saturating_sub(x));
        let height = height.min(self.height.saturating_sub(y));
        let mut rgb = Vec::with_capacity(width * height * 3);
        for row in y..y + height {
            let start = (row * self.width + x) * 3;
            rgb.extend_from_slice(&self.rgb[start..start + width * 3]);
        }
        Self { width, height, rgb }
    }

    pub fn resize(&self, width: usize, height: usize) -> Self {
        if (width, height) == (self.width, self.height) {
            return self.clone();
        }
        if width == 0 || height == 0 || self.width == 0 || self.height == 0 {
            return Self::blank(width, height);
        }
        let columns = taps(self.width, width);
        let mut wide = vec![0f32; width * self.height * 3];
        for row in 0..self.height {
            let source = &self.rgb[row * self.width * 3..(row + 1) * self.width * 3];
            let target = &mut wide[row * width * 3..(row + 1) * width * 3];
            for (x, (first, weights)) in columns.iter().enumerate() {
                for (offset, weight) in weights.iter().enumerate() {
                    let at = (first + offset) * 3;
                    for channel in 0..3 {
                        target[x * 3 + channel] += f32::from(source[at + channel]) * weight;
                    }
                }
            }
        }
        let rows = taps(self.height, height);
        let mut rgb = vec![0u8; width * height * 3];
        let mut line = vec![0f32; width * 3];
        for (y, (first, weights)) in rows.iter().enumerate() {
            line.fill(0.0);
            for (offset, weight) in weights.iter().enumerate() {
                let source = &wide[(first + offset) * width * 3..(first + offset + 1) * width * 3];
                for (sum, value) in line.iter_mut().zip(source) {
                    *sum += value * weight;
                }
            }
            for (out, sum) in rgb[y * width * 3..(y + 1) * width * 3]
                .iter_mut()
                .zip(&line)
            {
                *out = sum.round().clamp(0.0, 255.0) as u8;
            }
        }
        Self { width, height, rgb }
    }

    pub fn paste(&mut self, other: &Self, x: usize, y: usize) {
        let width = other.width.min(self.width.saturating_sub(x));
        let height = other.height.min(self.height.saturating_sub(y));
        for row in 0..height {
            let from = row * other.width * 3;
            let to = ((y + row) * self.width + x) * 3;
            self.rgb[to..to + width * 3].copy_from_slice(&other.rgb[from..from + width * 3]);
        }
    }

    pub fn encode_jpeg(&self, quality: u8) -> Result<Vec<u8>, PictureError> {
        let (Ok(width), Ok(height)) = (u16::try_from(self.width), u16::try_from(self.height))
        else {
            return Err(PictureError::Huge {
                width: self.width,
                height: self.height,
            });
        };
        let mut out = Vec::new();
        let mut encoder = Encoder::new(&mut out, quality);
        encoder.set_optimized_huffman_tables(true);
        encoder
            .encode(&self.rgb, width, height, ColorType::Rgb)
            .map_err(|error| PictureError::Encode(error.to_string()))?;
        Ok(out)
    }
}

fn taps(source: usize, target: usize) -> Vec<(usize, Vec<f32>)> {
    let scale = source as f32 / target as f32;
    let support = scale.max(1.0);
    (0..target)
        .map(|at| {
            let center = (at as f32 + 0.5) * scale;
            let first = (center - support).floor().max(0.0) as usize;
            let last = ((center + support).ceil() as usize).clamp(first + 1, source);
            let mut weights: Vec<f32> = (first..last)
                .map(|index| (1.0 - ((index as f32 + 0.5 - center) / support).abs()).max(0.0))
                .collect();
            let total: f32 = weights.iter().sum();
            if total > 0.0 {
                weights.iter_mut().for_each(|weight| *weight /= total);
            } else {
                weights.fill(0.0);
                let nearest = (center as usize).min(source - 1) - first;
                if let Some(weight) = weights.get_mut(nearest) {
                    *weight = 1.0;
                }
            }
            (first, weights)
        })
        .collect()
}
