//! Scale decoded NV12 pictures and convert them to RGBA.

/// One picture in the memory of the decoder. `stride` counts the bytes from one
/// row to the next, in both planes.
pub struct Picture<'a> {
    pub luma: &'a [u8],
    pub chroma: &'a [u8],
    pub stride: usize,
    /// Visible size, always even.
    pub size: (usize, usize),
}

/// Integer factors for a conversion to RGB, with `SHIFT` fractional bits.
#[derive(Clone, Copy)]
pub struct Color {
    black: i32,
    luma: i32,
    red: i32,
    green: (i32, i32),
    blue: i32,
}

const SHIFT: i32 = 16;

impl Color {
    pub const BT601: (f64, f64) = (0.299, 0.114);
    pub const BT709: (f64, f64) = (0.2126, 0.0722);

    /// `full` means that luma uses all 256 values instead of 16 to 235.
    pub fn new((red, blue): (f64, f64), full: bool) -> Self {
        let (black, luma, chroma) = if full {
            (0, 1.0, 1.0)
        } else {
            (16, 255.0 / 219.0, 255.0 / 224.0)
        };
        let green = 1.0 - red - blue;
        let fixed = |factor: f64| (factor * f64::from(1 << SHIFT)).round() as i32;
        Self {
            black,
            luma: fixed(luma),
            red: fixed(chroma * 2.0 * (1.0 - red)),
            green: (
                fixed(chroma * 2.0 * (1.0 - blue) * blue / green),
                fixed(chroma * 2.0 * (1.0 - red) * red / green),
            ),
            blue: fixed(chroma * 2.0 * (1.0 - blue)),
        }
    }

    fn rgba(self, luma: u8, [u, v]: [u8; 2]) -> [u8; 4] {
        let light = (i32::from(luma) - self.black) * self.luma + (1 << (SHIFT - 1));
        let (u, v) = (i32::from(u) - 128, i32::from(v) - 128);
        let value = |sum: i32| (sum >> SHIFT).clamp(0, 255) as u8;
        [
            value(light + v * self.red),
            value(light - u * self.green.0 - v * self.green.1),
            value(light + u * self.blue),
            255,
        ]
    }
}

/// Opaque RGBA pixels, not larger than the picture. `None` if a plane is too short.
pub fn rgba(picture: &Picture, (width, height): (usize, usize), color: Color) -> Option<Vec<u8>> {
    let &Picture {
        luma,
        chroma,
        stride,
        size,
    } = picture;
    let half = (size.0 / 2, size.1 / 2);
    let colors = (width.min(half.0), height.min(half.1));
    let luma = shrink::<1>(luma, stride, size, (width, height))?;
    let chroma = shrink::<2>(chroma, stride, half, colors)?;
    let mut out = Vec::with_capacity(width * height * 4);
    for (y, row) in luma.chunks_exact(width).enumerate() {
        let chroma = &chroma[y * colors.1 / height * colors.0..][..colors.0];
        for (x, [value]) in row.iter().enumerate() {
            out.extend(color.rgba(*value, chroma[x * colors.0 / width]));
        }
    }
    Some(out)
}

/// Every output value is the average of the area that it covers in the source.
/// The sums fit in 32 bits for any picture that `samples` accepts.
fn shrink<const N: usize>(
    plane: &[u8],
    stride: usize,
    (width, height): (usize, usize),
    (to_width, to_height): (usize, usize),
) -> Option<Vec<[u8; N]>> {
    let columns: Vec<Vec<_>> = (0..to_width)
        .map(|x| parts(x, width, to_width).collect())
        .collect();
    let area = (width * height) as u32;
    let mut out = Vec::with_capacity(to_width * to_height);
    let mut sums = vec![[0; N]; width];
    for y in 0..to_height {
        sums.fill([0; N]);
        for (row, weight) in parts(y, height, to_height) {
            let (row, _) = plane
                .get(row * stride..)?
                .get(..width * N)?
                .as_chunks::<N>();
            for (sum, value) in sums.iter_mut().zip(row) {
                for (sum, value) in sum.iter_mut().zip(value) {
                    *sum += u32::from(*value) * weight;
                }
            }
        }
        for parts in &columns {
            let mut total = [area / 2; N];
            for (column, weight) in parts {
                for (total, sum) in total.iter_mut().zip(sums[*column]) {
                    *total += sum * weight;
                }
            }
            out.push(total.map(|sum| (sum / area) as u8));
        }
    }
    Some(out)
}

/// Source positions below one output position and their share of it. The shares
/// add up to `from`.
fn parts(at: usize, from: usize, to: usize) -> impl Iterator<Item = (usize, u32)> {
    let (start, end) = (at * from, (at + 1) * from);
    (start / to..end.div_ceil(to)).map(move |source| {
        let share = ((source + 1) * to).min(end) - (source * to).max(start);
        (source, share as u32)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture with one color per half, 2 bytes of padding after each row.
    fn halves(size: (usize, usize), left: [u8; 3], right: [u8; 3]) -> (Vec<u8>, Vec<u8>, usize) {
        let stride = size.0 + 2;
        let row = |values: [&[u8]; 2], count: usize, step: usize| {
            let mut row: Vec<_> = (0..count)
                .flat_map(|x| values[usize::from(x >= count / 2)][..step].to_vec())
                .collect();
            row.resize(stride, 0x55);
            row
        };
        let half = (size.0 / 2, size.1 / 2);
        let luma = row([&left[..1], &right[..1]], size.0, 1).repeat(size.1);
        let chroma = row([&left[1..], &right[1..]], half.0, 2).repeat(half.1);
        (luma, chroma, stride)
    }

    #[test]
    fn standard_colors_have_the_expected_rgb_values() {
        let video = Color::new(Color::BT601, false);
        let hd = Color::new(Color::BT709, false);
        let full = Color::new(Color::BT601, true);
        for (color, [y, u, v], expected) in [
            (video, [16, 128, 128], [0, 0, 0]),
            (video, [235, 128, 128], [255, 255, 255]),
            (video, [81, 90, 240], [254, 0, 0]),
            (video, [145, 54, 34], [0, 255, 1]),
            (video, [41, 240, 110], [0, 0, 255]),
            (hd, [63, 102, 240], [255, 1, 0]),
            (hd, [173, 42, 26], [0, 255, 1]),
            (hd, [32, 240, 118], [1, 0, 255]),
            (full, [0, 128, 128], [0, 0, 0]),
            (full, [255, 128, 128], [255, 255, 255]),
            (full, [76, 85, 255], [254, 0, 0]),
            // Outside the nominal range.
            (video, [255, 255, 255], [255, 125, 255]),
            (video, [0, 0, 0], [0, 135, 0]),
        ] {
            let [r, g, b, a] = color.rgba(y, [u, v]);
            let near = [r, g, b]
                .iter()
                .zip(expected)
                .all(|(a, b)| a.abs_diff(b) <= 1);
            assert!(near && a == 255, "{y} {u} {v}: {r} {g} {b}");
        }
    }

    #[test]
    fn scaling_keeps_positions_and_ignores_padding() {
        let color = Color::new(Color::BT601, false);
        let (left, right) = ([81, 90, 240], [41, 240, 110]);
        for (size, to) in [
            ((64, 48), (64, 48)),
            ((64, 48), (32, 24)),
            ((96, 64), (64, 43)),
            ((1920, 1080), (640, 360)),
            ((50, 48), (7, 5)),
        ] {
            let (luma, chroma, stride) = halves(size, left, right);
            let picture = Picture {
                luma: &luma,
                chroma: &chroma,
                stride,
                size,
            };
            let out = rgba(&picture, to, color).unwrap();
            assert_eq!(out.len(), to.0 * to.1 * 4);
            for row in out.chunks(to.0 * 4) {
                let pixel = |x: usize| <[u8; 4]>::try_from(&row[x * 4..][..4]).unwrap();
                assert_eq!(pixel(0), color.rgba(left[0], [left[1], left[2]]));
                assert_eq!(pixel(to.0 / 2 - 2), pixel(0), "{size:?} {to:?}");
                assert_eq!(pixel(to.0 - 1), color.rgba(right[0], [right[1], right[2]]));
                assert_eq!(pixel(to.0 / 2 + 1), pixel(to.0 - 1), "{size:?} {to:?}");
            }
        }
    }

    #[test]
    fn an_output_value_is_the_average_of_its_area() {
        let plane = [0, 10, 20, 30, 40, 50];
        assert_eq!(
            shrink::<1>(&plane, 6, (6, 1), (2, 1)).unwrap(),
            [[10], [40]]
        );
        assert_eq!(shrink::<2>(&plane, 6, (3, 1), (1, 1)).unwrap(), [[20, 30]]);
        assert_eq!(shrink::<1>(&plane, 3, (3, 2), (1, 1)).unwrap(), [[25]]);
        // One and a half source values each.
        assert_eq!(shrink::<1>(&plane, 6, (3, 1), (2, 1)).unwrap(), [[3], [17]]);
        let white = vec![255; 1920 * 1088];
        let out = shrink::<1>(&white, 1920, (1920, 1088), (1, 1)).unwrap();
        assert_eq!(out, [[255]]);
        for (from, to) in [(1920, 640), (1000, 640), (49, 48), (7, 7), (1920, 1)] {
            let shares = |at| parts(at, from, to).map(|(_, share)| share).sum::<u32>();
            assert!((0..to).all(|at| shares(at) == from as u32));
        }
    }

    #[test]
    fn short_planes_are_refused() {
        let (luma, chroma, stride) = halves((64, 48), [81, 90, 240], [41, 240, 110]);
        let convert = |luma, chroma| {
            let picture = Picture {
                luma,
                chroma,
                stride,
                size: (64, 48),
            };
            rgba(&picture, (32, 24), Color::new(Color::BT601, false))
        };
        assert!(convert(&luma, &chroma).is_some());
        // The last row may end immediately after the final pixel.
        assert!(convert(&luma[..luma.len() - 2], &chroma[..chroma.len() - 2]).is_some());
        assert!(convert(&luma[..luma.len() - 3], &chroma).is_none());
        assert!(convert(&luma, &chroma[..chroma.len() - 3]).is_none());
    }
}
