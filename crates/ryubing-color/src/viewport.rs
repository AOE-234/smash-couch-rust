//! The first viewport, translated from StateUpdater, SupportBufferUpdater,
//! EmitterContext and Metal's EncoderStateManager. The Apple viewport stays
//! positive in height. The vertex shader applies the equivalent Y reversal.
use super::{
    Error, Result, State,
    reg::{SCREEN_X, SCREEN_Y, Y_CONTROL},
};

const TRANSFORM: u32 = 0xa00;
const EXTENTS: u32 = 0xc00;
const DEPTH_MODE: u32 = 0xd7c;
const CULL: u32 = 0x1918;
const FRONT: u32 = 0x191c;
const FACE: u32 = 0x1920;
const ENABLE: u32 = 0x192c;

pub(super) fn handles(offset: u32) -> bool {
    // Only viewport zero can be selected by the current vertex translator.
    // The other state records may still be written in one sequential burst.
    matches!(
        offset,
        0x0a00..=0x0cfc | DEPTH_MODE | CULL | FRONT | FACE | ENABLE
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cull {
    None,
    Front,
    Back,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Viewport {
    region: [u32; 6],
    transform: [u32; 8],
    pub cull: Cull,
    pub clockwise: bool,
}

impl Viewport {
    /// Apple origin X/Y, width/height, near and far depth.
    pub fn region(&self) -> [f64; 6] {
        self.region.map(|v| f64::from(f32::from_bits(v)))
    }

    /// Two float4 values for vertex buffer index one. The first scales XYZ
    /// and supplies the depth coefficient of W. The second translates XY.
    pub fn transform(&self) -> [f32; 8] {
        self.transform.map(f32::from_bits)
    }
}

impl State {
    pub(super) fn viewport(&self) -> Result<Option<Viewport>> {
        let y_control = self.get(Y_CONTROL);
        if y_control & !0x11 != 0 {
            return Err(Error::Unsupported("Y control"));
        }
        let cull = if self.get(CULL) & 1 == 0 {
            Cull::None
        } else {
            match self.get(FACE) {
                0x404 => Cull::Front,
                0x405 => Cull::Back,
                0x408 => return Ok(None),
                _ => return Err(Error::Unsupported("triangle culling")),
            }
        };
        // StateUpdater inverts upper-left winding. EnumConversion reverses
        // GAL winding for Metal, cancelling the first reversal unless flipped.
        let clockwise = match self.get(FRONT) {
            0x900 => true,
            0x901 => false,
            _ if cull == Cull::None => false,
            _ => return Err(Error::Unsupported("triangle winding")),
        } ^ (y_control & 0x10 != 0);

        let float = |offset| f32::from_bits(self.get(offset));
        let [mut near, mut far] = [float(EXTENTS + 8), float(EXTENTS + 12)];
        let tz = float(TRANSFORM + 20);
        let remap_depth = if near.is_finite() && far.is_finite() && near != far {
            tz != near && tz != far
        } else {
            self.get(DEPTH_MODE) & 1 == 0
        };

        let (x, y, width, height, x_mul, y_mul, x_add, y_add) = if self.get(ENABLE) == 0 {
            // ScreenScissorState stores x,width and y,height, respectively.
            let edge = |word: u32| ((word & 0xffff) + (word >> 16)) as f32;
            let w = edge(self.get(SCREEN_X));
            let h = edge(self.get(SCREEN_Y));
            if w == 0. || h == 0. {
                return Ok(None);
            }
            (near, far) = (0., 1.);
            (0., 0., w, h, 2. / w, -2. / h, -1., 1.)
        } else {
            let sx = float(TRANSFORM).abs();
            let mut sy = float(TRANSFORM + 4);
            let sz = float(TRANSFORM + 8);
            let tx = float(TRANSFORM + 12);
            let ty = float(TRANSFORM + 16);
            if ![sx, sy, sz, tx, ty, tz, near, far]
                .iter()
                .all(|v| v.is_finite())
            {
                return Err(Error::Bounds);
            }
            if sx == 0. || sy == 0. {
                return Ok(None);
            }
            match self.get(TRANSFORM + 24) & 0x7777 {
                0x6420 => {}
                0x6430 => sy = -sy,
                _ => return Err(Error::Unsupported("viewport swizzle")),
            }
            if y_control & 1 != 0 {
                sy = -sy;
            }
            if sz < 0. {
                std::mem::swap(&mut near, &mut far);
            }
            (
                tx - sx,
                ty - sy.abs(),
                sx * 2.,
                sy.abs() * 2.,
                1.,
                -sy.signum(),
                0.,
                0.,
            )
        };
        // Reject extreme guest parameters before passing any to the driver.
        if !(0.0..=16384.).contains(&width)
            || !(0.0..=16384.).contains(&height)
            || x < -32768.
            || y < -32768.
            || x + width > 32768.
            || y + height > 32768.
        {
            return Err(Error::Bounds);
        }
        let (z_mul, w_mul) = if remap_depth { (0.5, 0.5) } else { (1., 0.) };
        let transform = [x_mul, y_mul, z_mul, w_mul, x_add, y_add, 0., 0.].map(f32::to_bits);
        Ok(Some(Viewport {
            region: [x, y, width, height, near.clamp(0., 1.), far.clamp(0., 1.)].map(f32::to_bits),
            transform,
            cull,
            clockwise,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured() -> State {
        let mut s = State([0; super::super::WORDS]);
        for (reg, value) in [
            (0xa00, 160f32),
            (0xa04, 90.),
            (0xa08, 1.),
            (0xa0c, 200.),
            (0xa10, 100.),
            (0xc0c, 1.),
        ] {
            s.0[reg / 4] = value.to_bits();
        }
        s.0[0xa18 / 4] = 0x6420;
        s.0[0x192c / 4] = 1;
        s
    }

    fn position(v: Viewport, [x, y, z, w]: [f32; 4]) -> [f64; 3] {
        let [u, v0, d, k, dx, dy, _, _] = v.transform();
        let [ox, oy, width, height, n, f] = v.region();
        let nx = x.mul_add(u, dx) / w;
        let ny = y.mul_add(v0, dy) / w;
        let nz = z.mul_add(d, w * k) / w;
        [
            ox + (1. + nx as f64) * width / 2.,
            oy + (1. - ny as f64) * height / 2.,
            n + nz as f64 * (f - n),
        ]
    }

    #[test]
    fn original_screen_coordinates_survive_the_disabled_transform() {
        let mut s = State([0; super::super::WORDS]);
        s.0[0xff4 / 4] = (60 << 16) | 4;
        s.0[0xff8 / 4] = (30 << 16) | 2;
        let v = s.viewport().unwrap().unwrap();
        assert_eq!(v.region(), [0., 0., 64., 32., 0., 1.]);
        assert_eq!(position(v, [4., 6., -1., 1.]), [4., 6., 0.]);
        assert_eq!(position(v, [64., 32., 1., 1.]), [64., 32., 1.]);
        s.0[0xd7c / 4] = 1;
        let v = s.viewport().unwrap().unwrap();
        assert_eq!(position(v, [0., 0., 0.25, 1.]), [0., 0., 0.25]);
    }

    #[test]
    fn vectors_use_reversed_height_without_requesting_a_negative_metal_extent() {
        let mut s = configured();
        let v = s.viewport().unwrap().unwrap();
        assert_eq!(v.region(), [40., 10., 320., 180., 0., 1.]);
        assert_eq!(position(v, [1., 1., 0., 1.]), [360., 190., 0.]);
        s.0[0x13ac / 4] = 1;
        let v = s.viewport().unwrap().unwrap();
        assert_eq!(position(v, [-1., 1., 1., 1.]), [40., 10., 1.]);
        s.0[0xa18 / 4] = 0x6430;
        s.0[0xa08 / 4] = (-0.5f32).to_bits();
        s.0[0xa14 / 4] = 0.5f32.to_bits();
        let v = s.viewport().unwrap().unwrap();
        assert_eq!(position(v, [0., 2., -2., 2.]), [200., 190., 1.]);
        assert_eq!(position(v, [0., 2., 2., 2.]), [200., 190., 0.]);
    }

    #[test]
    fn cull_both_skips_a_draw_and_invalid_transforms_are_rejected() {
        let mut s = configured();
        s.0[0x1918 / 4] = 1;
        s.0[0x191c / 4] = 0x900;
        s.0[0x1920 / 4] = 0x405;
        let v = s.viewport().unwrap().unwrap();
        assert_eq!(v.cull, Cull::Back);
        assert!(v.clockwise);
        s.0[0x13ac / 4] = 0x10;
        assert!(!s.viewport().unwrap().unwrap().clockwise);
        s.0[0x1920 / 4] = 0x408;
        assert!(s.viewport().unwrap().is_none());
        for bad in [f32::NAN, f32::INFINITY, 100_000.] {
            let mut s = configured();
            s.0[0xa04 / 4] = bad.to_bits();
            assert!(s.viewport().is_err());
        }
        s = configured();
        s.0[0xa18 / 4] = 0x4444;
        assert!(s.viewport().is_err());
    }
}
