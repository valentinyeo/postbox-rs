//! Pixel geometry shared by the Windows decoder and platform-independent tests.

use crate::video::VideoFrame;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Aperture {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Aperture {
    pub fn fits(self, width: u32, height: u32) -> bool {
        self.width > 0
            && self.height > 0
            && self.x.checked_add(self.width).is_some_and(|x| x <= width)
            && self.y.checked_add(self.height).is_some_and(|y| y <= height)
    }
}

/// Contiguous buffers start at the lowest address, unlike Lock2D's top-row pointer.
pub(crate) fn rgb32_to_rgba(
    buffer: &[u8],
    stride: i32,
    width: u32,
    height: u32,
) -> Option<Vec<u8>> {
    let rows = usize::try_from(height).ok()?;
    let row_bytes = usize::try_from(width).ok()?.checked_mul(4)?;
    let pitch = stride.unsigned_abs() as usize;
    if rows == 0 || row_bytes == 0 || pitch < row_bytes {
        return None;
    }
    let needed = pitch.checked_mul(rows - 1)?.checked_add(row_bytes)?;
    if buffer.len() < needed {
        return None;
    }
    let mut out = vec![0; row_bytes.checked_mul(rows)?];
    for (row, dst) in out.chunks_exact_mut(row_bytes).enumerate() {
        let src_row = if stride < 0 { rows - 1 - row } else { row };
        let start = src_row * pitch;
        copy_bgrx_row(&buffer[start..start + row_bytes], dst);
    }
    Some(out)
}

pub(crate) fn copy_bgrx_row(src: &[u8], dst: &mut [u8]) {
    for (src, dst) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0)
    {
        dst.copy_from_slice(&[src[2], src[1], src[0], 255]);
    }
}

pub(crate) fn display_size(
    width: u32,
    height: u32,
    aperture: Option<Aperture>,
    rotation: u32,
) -> (u32, u32) {
    let (width, height) = aperture
        .filter(|a| a.fits(width, height))
        .map(|a| (a.width, a.height))
        .unwrap_or((width, height));
    if matches!(rotation, 90 | 270) {
        (height, width)
    } else {
        (width, height)
    }
}

pub(crate) fn crop_and_rotate(
    frame: VideoFrame,
    aperture: Option<Aperture>,
    rotation: u32,
) -> Option<VideoFrame> {
    let crop = aperture.filter(|a| a.fits(frame.width, frame.height));
    if crop.is_none() && !matches!(rotation, 90 | 180 | 270) {
        return Some(frame);
    }
    let area = crop.unwrap_or(Aperture {
        x: 0,
        y: 0,
        width: frame.width,
        height: frame.height,
    });
    let (width, height) = display_size(frame.width, frame.height, crop, rotation);
    let mut rgba = vec![0; (u64::from(width) * u64::from(height) * 4).try_into().ok()?];
    for y in 0..area.height {
        for x in 0..area.width {
            let (dx, dy) = match rotation {
                90 => (area.height - 1 - y, x),
                180 => (area.width - 1 - x, area.height - 1 - y),
                270 => (y, area.width - 1 - x),
                _ => (x, y),
            };
            let src = (((y + area.y) as usize) * frame.width as usize + (x + area.x) as usize) * 4;
            let dst = ((dy as usize) * width as usize + dx as usize) * 4;
            rgba[dst..dst + 4].copy_from_slice(&frame.rgba[src..src + 4]);
        }
    }
    VideoFrame::new(width, height, frame.pts_ms, rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padded_positive_and_negative_strides_preserve_every_pixel() {
        for stride in [480 * 4i32, -512 * 4] {
            let width = 478;
            let height = 3;
            let pitch = stride.unsigned_abs() as usize;
            let mut bytes = vec![0xee; pitch * height];
            let mut expected = Vec::new();
            for row in 0..height {
                let src_row = if stride < 0 { height - 1 - row } else { row };
                for x in 0..width {
                    let offset = src_row * pitch + x * 4;
                    bytes[offset..offset + 4].copy_from_slice(&[x as u8, row as u8, 17, 0]);
                    expected.extend_from_slice(&[17, row as u8, x as u8, 255]);
                }
            }
            assert_eq!(
                rgb32_to_rgba(&bytes, stride, width as u32, height as u32),
                Some(expected)
            );
        }
    }

    #[test]
    fn invalid_strides_and_short_buffers_are_rejected() {
        assert!(rgb32_to_rgba(&[0; 4], 2, 1, 1).is_none());
        assert!(rgb32_to_rgba(&[0; 8], 4, 2, 1).is_none());
        assert!(rgb32_to_rgba(&[0; 15], 8, 2, 2).is_none());
        assert!(rgb32_to_rgba(&[], 0, 0, 0).is_none());
    }

    fn frame() -> VideoFrame {
        VideoFrame::new(3, 2, 42, (1..=6).flat_map(|n| [n, 0, 0, 255]).collect()).unwrap()
    }

    fn red(frame: &VideoFrame) -> Vec<u8> {
        frame.rgba.as_chunks::<4>().0.iter().map(|p| p[0]).collect()
    }

    #[test]
    fn rotations_are_clockwise_and_swap_dimensions() {
        for (rotation, size, expected) in [
            (90, (2, 3), vec![4, 1, 5, 2, 6, 3]),
            (180, (3, 2), vec![6, 5, 4, 3, 2, 1]),
            (270, (2, 3), vec![3, 6, 2, 5, 1, 4]),
        ] {
            let rotated = crop_and_rotate(frame(), None, rotation).unwrap();
            assert_eq!((rotated.width, rotated.height), size);
            assert_eq!(red(&rotated), expected);
            assert_eq!(rotated.pts_ms, 42);
        }
    }

    #[test]
    fn aperture_is_cropped_before_rotation_and_invalid_crops_are_ignored() {
        let crop = Aperture {
            x: 1,
            y: 0,
            width: 2,
            height: 2,
        };
        let cropped = crop_and_rotate(frame(), Some(crop), 0).unwrap();
        assert_eq!((cropped.width, cropped.height), (2, 2));
        assert_eq!(red(&cropped), vec![2, 3, 5, 6]);
        assert_eq!(
            red(&crop_and_rotate(frame(), Some(crop), 90).unwrap()),
            vec![5, 2, 6, 3]
        );
        for invalid in [
            Aperture { x: 2, ..crop },
            Aperture { width: 0, ..crop },
            Aperture {
                x: u32::MAX,
                ..crop
            },
        ] {
            assert!(!invalid.fits(3, 2));
            assert_eq!(crop_and_rotate(frame(), Some(invalid), 0), Some(frame()));
        }
        assert_eq!(
            display_size(
                480,
                272,
                Some(Aperture {
                    x: 0,
                    y: 0,
                    width: 478,
                    height: 270,
                }),
                90
            ),
            (270, 478)
        );
    }
}
