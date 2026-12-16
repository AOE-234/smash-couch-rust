//! Direct port of the GAL format table, Window.Present crop calculations,
//! DrawableSizeRequest, framebuffer staging and the Metal presentation path.
mod format;
pub mod pacing;
pub use format::Format;
#[cfg(target_os = "macos")]
mod native;
#[cfg(target_os = "macos")]
pub use native::*;

use ryubing_texture::scanout_layout;
use std::sync::atomic::{AtomicU64, Ordering};
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("This Mac did not provide a Metal graphics device.")]
    Device,
    #[error("Metal could not allocate a graphics resource.")]
    Allocation,
    #[error("This graphics format is not available in the Rust renderer.")]
    Format,
    #[error("The requested image size or crop is invalid.")]
    Extent,
    #[error("The image data is incomplete.")]
    Short,
    #[error("The Metal shader could not be prepared.")]
    Shader,
    #[error("Metal could not prepare or complete the command.")]
    Command,
    #[error("The Mac window has no surface ready for drawing.")]
    Drawable,
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Default)]
pub struct DrawableSizeRequest {
    pending: AtomicU64,
}
impl DrawableSizeRequest {
    pub fn request(&self, width: u32, height: u32) {
        if width > 0 && height > 0 {
            self.pending
                .store((width as u64) << 32 | height as u64, Ordering::Release)
        }
    }
    pub fn take(&self) -> Option<(u32, u32)> {
        let pair = self.pending.swap(0, Ordering::AcqRel);
        (pair != 0).then_some(((pair >> 32) as u32, pair as u32))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Crop {
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
    pub flip_x: bool,
    pub flip_y: bool,
    pub stretch: bool,
    pub aspect: [u32; 2],
}
impl Default for Crop {
    fn default() -> Self {
        Self {
            left: 0,
            right: 0,
            top: 0,
            bottom: 0,
            flip_x: false,
            flip_y: false,
            stretch: false,
            aspect: [16, 9],
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Blit {
    /// In Metal drawable pixels.
    pub viewport: [u32; 4],
    /// Left, right, top, bottom. Flips are encoded in the coordinate order.
    pub texcoords: [f32; 4],
}
impl Crop {
    pub fn plan(self, source: [u32; 2], window: [u32; 2]) -> Result<Blit> {
        let [sw, sh] = source;
        let [w, h] = window;
        let [ax, ay] = self.aspect;
        if sw == 0 || sh == 0 || w == 0 || h == 0 || ax == 0 || ay == 0 {
            return Err(Error::Extent);
        }
        let right = if self.right == 0 && self.left == 0 {
            sw
        } else {
            self.right
        };
        let bottom = if self.bottom == 0 && self.top == 0 {
            sh
        } else {
            self.bottom
        };
        if right > sw || bottom > sh || self.left >= right || self.top >= bottom {
            return Err(Error::Extent);
        }
        let (mut x, mut y) = (0, 0);
        if !self.stretch {
            let dw = (h as u64 * ax as u64 / ay as u64).min(w as u64) as u32;
            let dh = (w as u64 * ay as u64 / ax as u64).min(h as u64) as u32;
            if dw == 0 || dh == 0 {
                return Err(Error::Extent);
            }
            x = (w - dw) / 2;
            y = (h - dh) / 2;
        }
        let mut texcoords = [
            self.left as f32 / sw as f32,
            right as f32 / sw as f32,
            self.top as f32 / sh as f32,
            bottom as f32 / sh as f32,
        ];
        if self.flip_x {
            texcoords.swap(0, 1)
        }
        if self.flip_y {
            texcoords.swap(2, 3)
        }
        Ok(Blit {
            viewport: [x, y, w - 2 * x, h - 2 * y],
            texcoords,
        })
    }
}
/// One scanout plane. Keep metadata private so the byte count checked here
/// is still valid when Metal reads the slice.
pub struct Frame<'a> {
    width: u32,
    height: u32,
    format: Format,
    bytes: std::borrow::Cow<'a, [u8]>,
    pitch: usize,
}
impl<'a> Frame<'a> {
    pub fn linear(
        width: u32,
        height: u32,
        format: Format,
        pitch: usize,
        bytes: &'a [u8],
    ) -> Result<Self> {
        Self::make(
            width,
            height,
            format,
            pitch,
            std::borrow::Cow::Borrowed(bytes),
        )
    }
    fn make(
        width: u32,
        height: u32,
        format: Format,
        pitch: usize,
        bytes: std::borrow::Cow<'a, [u8]>,
    ) -> Result<Self> {
        if !matches!(
            format,
            Format::R8G8B8A8Unorm
                | Format::B8G8R8A8Unorm
                | Format::R8G8B8A8Srgb
                | Format::B8G8R8A8Srgb
        ) {
            return Err(Error::Format);
        }
        if width == 0
            || height == 0
            || width > 8192
            || height > 8192
            || pitch < width as usize * 4
            || pitch > 131072
            || !pitch.is_multiple_of(4)
        {
            return Err(Error::Extent);
        }
        if bytes.len() < pitch.checked_mul(height as usize).ok_or(Error::Extent)? {
            return Err(Error::Short);
        }
        Ok(Self {
            width,
            height,
            format,
            pitch,
            bytes,
        })
    }
    pub fn block_linear(
        width: u32,
        height: u32,
        format: Format,
        gob_y: usize,
        guest: &[u8],
    ) -> Result<Self> {
        if width == 0
            || height == 0
            || width > 8192
            || height > 8192
            || gob_y > 32
            || !gob_y.is_power_of_two()
        {
            return Err(Error::Extent);
        }
        let layout = scanout_layout(width, height, gob_y).map_err(|_| Error::Extent)?;
        if layout.host_size() > 256 * 1024 * 1024 {
            return Err(Error::Extent);
        }
        if layout.guest_size() > guest.len() {
            return Err(Error::Short);
        }
        let pitch = layout.mip(0).map_err(|_| Error::Extent)?.stride();
        let bytes = layout.unswizzle(guest).map_err(|_| Error::Short)?;
        Self::make(width, height, format, pitch, std::borrow::Cow::Owned(bytes))
    }
    pub fn pixels(&self) -> &[u8] {
        &self.bytes
    }
    pub fn dimensions(&self) -> [u32; 2] {
        [self.width, self.height]
    }
    pub fn format(&self) -> Format {
        self.format
    }
    pub fn row_bytes(&self) -> usize {
        self.pitch
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_crop_and_pillarbox() {
        let crop = Crop {
            left: 10,
            right: 90,
            flip_y: true,
            aspect: [4, 3],
            ..Crop::default()
        };
        let blit = crop.plan([100, 50], [1920, 1080]).unwrap();
        assert_eq!(blit.viewport, [240, 0, 1440, 1080]);
        assert_eq!(blit.texcoords, [0.1, 0.9, 1., 0.]);
    }
    #[test]
    fn growth_and_minimization() {
        let q = DrawableSizeRequest::default();
        q.request(800, 450);
        q.request(1280, 720);
        q.request(0, 0);
        assert_eq!(q.take(), Some((1280, 720)));
        assert_eq!(q.take(), None);
    }
    #[test]
    fn short_block_linear_surface_keeps_its_programmed_height() {
        let layout = scanout_layout(32, 8, 4).unwrap();
        assert_eq!(layout.guest_size(), 4096);
        let mut pixels = vec![0; layout.guest_size()];
        pixels[512..516].copy_from_slice(&[1, 2, 3, 4]);
        pixels[2048..2052].copy_from_slice(&[5, 6, 7, 8]);
        let format = Format::R8G8B8A8Unorm;
        let picture = Frame::block_linear(32, 8, format, 4, &pixels).unwrap();
        assert_eq!(&picture.pixels()[64..68], &[5, 6, 7, 8]);
        assert!(Frame::block_linear(32, 8, format, 4, &pixels[..1024]).is_err());
    }
    #[test]
    fn bounded_upload() {
        assert!(Frame::linear(2, 2, Format::B8G8R8A8Unorm, 8, &[0; 15]).is_err());
        assert!(Frame::linear(1, 1, Format::R8Uint, 4, &[0; 4]).is_err());
        assert!(Frame::block_linear(8193, 10, Format::R8G8B8A8Unorm, 1, &[]).is_err());
    }
}
