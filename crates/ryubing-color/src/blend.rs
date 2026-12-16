//! ThreedClassState, StateUpdater.UpdateBlendState and GAL.BlendDescriptor.
//! Only shader output zero is supported. Its blend state remains slot zero
//! when RtControl redirects the color attachment to a different surface.

use super::{Error, Result, State};

const MICROCODE: u32 = 0x0dd0;
const INDEPENDENT: u32 = 0x12e4;
const CONSTANT: u32 = 0x131c;
const COMMON: u32 = 0x133c;
const ENABLE: u32 = 0x1360;
const LOGIC: u32 = 0x19c4;
const PER_TARGET: u32 = 0x1e00;

pub(super) fn handles(offset: u32) -> bool {
    matches!(offset, MICROCODE | INDEPENDENT | 0x131c..=0x1328 | 0x133c..=0x137c | 0x19c4 | 0x19c8)
        || (PER_TARGET..PER_TARGET + 8 * 32).contains(&offset) && (offset - PER_TARGET) % 32 != 28
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Add,
    Subtract,
    ReverseSubtract,
    Minimum,
    Maximum,
}
impl Op {
    fn decode(n: u32) -> Result<Self> {
        Ok(match n {
            1 | 0x8006 => Self::Add,
            2 | 0x800a => Self::Subtract,
            3 | 0x800b => Self::ReverseSubtract,
            4 | 0x8007 => Self::Minimum,
            5 | 0x8008 => Self::Maximum,
            _ => return Err(Error::Unsupported("color blend operation")),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Factor {
    Zero,
    One,
    SrcColor,
    OneMinusSrcColor,
    SrcAlpha,
    OneMinusSrcAlpha,
    DstAlpha,
    OneMinusDstAlpha,
    DstColor,
    OneMinusDstColor,
    SrcAlphaSaturated,
    ConstantColor,
    OneMinusConstantColor,
    ConstantAlpha,
    OneMinusConstantAlpha,
}
impl Factor {
    fn decode(n: u32) -> Result<Self> {
        Ok(match n {
            1 | 0x4000 => Self::Zero,
            2 | 0x4001 => Self::One,
            3 | 0x4300 => Self::SrcColor,
            4 | 0x4301 => Self::OneMinusSrcColor,
            5 | 0x4302 => Self::SrcAlpha,
            6 | 0x4303 => Self::OneMinusSrcAlpha,
            7 | 0x4304 => Self::DstAlpha,
            8 | 0x4305 => Self::OneMinusDstAlpha,
            9 | 0x4306 => Self::DstColor,
            10 | 0x4307 => Self::OneMinusDstColor,
            11 | 0x4308 => Self::SrcAlphaSaturated,
            0xc001 => Self::ConstantColor,
            0xc002 => Self::OneMinusConstantColor,
            0xc003 => Self::ConstantAlpha,
            0xc004 => Self::OneMinusConstantAlpha,
            0x10..=0x13 | 0xc900..=0xc903 => {
                return Err(Error::Unsupported("dual-source blending"));
            }
            _ => return Err(Error::Unsupported("color blend factor")),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Equation {
    pub op: Op,
    pub src: Factor,
    pub dst: Factor,
}

/// Only these equations enter the render pipeline key. The constant color
/// is dynamic encoder state and may change between otherwise identical draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Equations {
    pub rgb: Equation,
    pub alpha: Equation,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Blend {
    pub equations: Option<Equations>,
    constant: [u32; 4],
}
impl Blend {
    pub fn constant(self) -> [f32; 4] {
        self.constant.map(f32::from_bits)
    }
}

impl State {
    pub(super) fn blend(&self) -> Result<Blend> {
        if self.get(LOGIC) & 1 != 0 {
            return Err(Error::Unsupported("logical color operation"));
        }
        if self.get(MICROCODE) != 0 {
            return Err(Error::Unsupported("advanced color blending"));
        }
        // BlendEnable[0] selects output zero in both modes. The old
        // BlendEnableCommon word is not read by StateUpdater.
        if self.get(ENABLE) & 1 == 0 {
            return Ok(Blend::default());
        }
        let independent = self.get(INDEPENDENT) & 1 != 0;
        let at = if independent { PER_TARGET } else { COMMON };
        let factor = |n| Factor::decode(self.get(at + n));
        let rgb = Equation {
            op: Op::decode(self.get(at + 4))?,
            src: factor(8)?,
            dst: factor(12)?,
        };
        // Record layouts differ by one word. The reference always supplies
        // the explicit alpha factors, independent of SeparateAlpha.
        let alpha = Equation {
            op: Op::decode(self.get(at + 16))?,
            src: factor(20)?,
            dst: factor(if independent { 24 } else { 28 })?,
        };
        let constant = std::array::from_fn(|i| self.get(CONSTANT + 4 * i as u32));
        if !constant.into_iter().all(|x| f32::from_bits(x).is_finite()) {
            return Err(Error::Unsupported("non-finite blend color"));
        }
        Ok(Blend {
            equations: Some(Equations { rgb, alpha }),
            constant,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn state(words: &[(u32, u32)]) -> State {
        let mut s = State([0; super::super::WORDS]);
        for &(at, word) in words {
            s.0[super::super::slot(at).unwrap()] = word;
        }
        s
    }
    #[test]
    fn both_layouts_choose_the_correct_alpha_factor_and_slot() {
        let s = state(&[
            (0x1360, 1),
            (0x1364, 0),
            (0x1340, 0x8006),
            (0x1344, 0x4302),
            (0x1348, 0x4303),
            (0x134c, 1),
            (0x1350, 2),
            (0x1354, 0xdead),
            (0x1358, 1),
            (0x131c, 0x3e80_0000),
            (0x1328, 0x3f80_0000),
            (0x1e04, 1),
            (0x1e08, 5),
            (0x1e0c, 6),
            (0x1e10, 0x8006),
            (0x1e14, 0x4001),
            (0x1e18, 0x4000),
        ]);
        let common = s.blend().unwrap();
        let mut switched = s.clone();
        switched.0[0x12e4 / 4] = 1;
        assert_eq!(switched.blend().unwrap(), common);
        let rules = common.equations.unwrap();
        assert_eq!(
            rules.rgb,
            Equation {
                op: Op::Add,
                src: Factor::SrcAlpha,
                dst: Factor::OneMinusSrcAlpha
            }
        );
        assert_eq!(
            rules.alpha,
            Equation {
                op: Op::Add,
                src: Factor::One,
                dst: Factor::Zero
            }
        );
        assert_eq!(common.constant(), [0.25, 0., 0., 1.]);
        switched.0[0x1e18 / 4] = 0xc004;
        assert_eq!(
            switched.blend().unwrap().equations.unwrap().alpha.dst,
            Factor::OneMinusConstantAlpha
        );
    }

    #[test]
    fn disabled_state_ignores_old_factors_but_never_emulates_other_modes() {
        let mut s = state(&[
            (0x135c, 1),
            (0x1360, 2),
            (0x1344, 0xc901),
            (0x131c, f32::NAN.to_bits()),
        ]);
        assert_eq!(s.blend().unwrap(), Blend::default());
        s.0[0x19c4 / 4] = 1;
        assert!(s.blend().is_err());
        s.0[0x19c4 / 4] = 0;
        s.0[0x0dd0 / 4] = 1;
        assert!(s.blend().is_err());
        for bad in [0, 0x10, 0x13, 0xc900, 0xc903, u32::MAX] {
            assert!(Factor::decode(bad).is_err());
        }
    }

    #[test]
    fn equivalent_encodings_share_one_pipeline_state() {
        for (i, n) in [
            0x4000, 0x4001, 0x4300, 0x4301, 0x4302, 0x4303, 0x4304, 0x4305, 0x4306, 0x4307, 0x4308,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(
                Factor::decode(i as u32 + 1).unwrap(),
                Factor::decode(n).unwrap()
            );
        }
        for (i, n) in [0x8006, 0x800a, 0x800b, 0x8007, 0x8008]
            .into_iter()
            .enumerate()
        {
            assert_eq!(Op::decode(i as u32 + 1).unwrap(), Op::decode(n).unwrap());
        }
        assert!(Op::decode(0).is_err());
        assert!(Op::decode(6).is_err());
    }
}
