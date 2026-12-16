//! From InstEmitFloatArithmetic, InstEmitFloatMinMax, InstEmitMultifunction
//! and EmitterContextInsts. Emit only unconditional FP32 operations whose
//! remaining fields are fully understood. No host shader or GPU is required.
use super::*;

const NEG: u64 = 1 << 48;
const ADD_SIGNS: u64 = NEG | (1 << 49) | (1 << 46) | (1 << 45);
const SAT: u64 = 1 << 50;
const SELECT: u64 = 7 << 39;
const SCALE: u64 = 7 << 41;
const MAD: u64 = NEG | (1 << 49) | SAT;

fn signed(value: Value, abs: bool, neg: bool) -> String {
    let operand = if abs {
        format!("abs({value})")
    } else {
        value.to_string()
    };
    if neg { format!("-{operand}") } else { operand }
}
fn clipped(expression: String, enabled: bool) -> String {
    if enabled {
        format!("clamp({expression}, 0.0f, 1.0f)")
    } else {
        expression
    }
}
fn immediate(raw: u64) -> Value {
    // InstEmitHelper.Imm20ToFloat shifts the split payload up 12 bits.
    let word = ((raw >> 20) & 0x7ffff) | ((raw >> 37) & 0x80000);
    Value::Bits((word as u32) << 12)
}

impl Translator {
    pub(super) fn float(&mut self, op: &Decoded) -> Result<String, ErrorKind> {
        let raw = op.raw;
        let bit = |b: u32| raw & (1u64 << b) != 0;
        let exact = |opcode: u64, fields: u64| -> Result<(), ErrorKind> {
            if raw & !fields == opcode | PT {
                Ok(())
            } else {
                Err(UnsupportedEncoding)
            }
        };
        let a = ((raw >> 8) & 0xff) as usize;
        let b = ((raw >> 20) & 0xff) as usize;
        let c = ((raw >> 39) & 0xff) as usize;
        let imm32 = Value::Bits(((raw & IMM32) >> 20) as u32);
        // Even when the decoder recognizes an instruction family, reject
        // reserved and unsupported bits before looking up its inputs.
        let (opcode, fields) = match op.emitter {
            "FaddR" => (0x5c58, RD | RA | RB | ADD_SIGNS | SAT),
            "FaddI" => (0x3858, RD | RA | IMM20 | ADD_SIGNS | SAT),
            "FaddC" => (0x4c58, RD | RA | CBUF | ADD_SIGNS | SAT),
            "Fadd32i" => (0x0800, RD | RA | IMM32 | (ADD_SIGNS << 8)),
            "FmulR" => (0x5c68, RD | RA | RB | SCALE | NEG | SAT),
            "FmulI" => (0x3868, RD | RA | IMM20 | SCALE | NEG | SAT),
            "FmulC" => (0x4c68, RD | RA | CBUF | SCALE | NEG | SAT),
            "Fmul32i" => (0x1e00, RD | RA | IMM32 | (1 << 55)),
            "FfmaR" => (0x5980, RD | RA | RB | RC | MAD),
            "FfmaI" => (0x3280, RD | RA | IMM20 | RC | MAD),
            "FfmaC" => (0x4980, RD | RA | CBUF | RC | MAD),
            "FfmaRc" => (0x5180, RD | RA | CBUF | RC | MAD),
            "Ffma32i" => (0x0c00, RD | RA | IMM32 | (1 << 55) | (3 << 56)),
            "FmnmxR" => (0x5c60, RD | RA | RB | ADD_SIGNS | (15 << 39)),
            "FmnmxI" => (0x3860, RD | RA | IMM20 | ADD_SIGNS | (15 << 39)),
            "FmnmxC" => (0x4c60, RD | RA | CBUF | ADD_SIGNS | (15 << 39)),
            "RroR" => (0x5c90, RD | RB | (1 << 39) | (1 << 45) | (1 << 49)),
            "RroI" => (0x3890, RD | IMM20 | (1 << 39) | (1 << 45) | (1 << 49)),
            "RroC" => (0x4c90, RD | CBUF | (1 << 39) | (1 << 45) | (1 << 49)),
            "Mufu" => (0x5080, RD | RA | (15 << 20) | (1 << 46) | NEG | SAT),
            _ => return Err(UnsupportedEncoding),
        };
        exact(opcode << 48, fields)?;
        if op.emitter == "Mufu" {
            let operation = (raw >> 20) & 15;
            let func = match operation {
                0 => "cos",
                1 => "sin",
                2 => "exp2",
                3 => "log2",
                4 => "",
                5 => "rsqrt",
                8 => "sqrt",
                _ => return Err(UnsupportedEncoding),
            };
            let x = signed(self.read(a)?, bit(46), bit(48));
            let expression = if operation == 4 {
                format!("1.0f / ({x})")
            } else {
                format!("{func}({x})")
            };
            return Ok(clipped(expression, bit(50)));
        }
        if op.emitter.starts_with("Fmnmx") && raw & SELECT != SELECT {
            return Err(UnsupportedEncoding);
        }
        let rhs = match op.emitter {
            "FfmaRc" => self.read(c)?,
            "Fmul32i" | "Fadd32i" | "Ffma32i" => imm32,
            "FaddR" | "FmulR" | "FfmaR" | "FmnmxR" | "RroR" => self.read(b)?,
            "FaddI" | "FmulI" | "FfmaI" | "FmnmxI" | "RroI" => immediate(raw),
            "FaddC" | "FmulC" | "FfmaC" | "FmnmxC" | "RroC" => self.operand(raw)?,
            _ => return Err(UnsupportedEncoding),
        };
        if op.emitter.starts_with("Rro") {
            // Ryubing delegates both range-reduction modes to the following
            // MUFU operation. Preserve their source sign and magnitude.
            return Ok(signed(rhs, bit(49), bit(45)));
        }
        let lhs = self.read(a)?;
        let full = op.emitter.ends_with("32i");
        let sat = if full { bit(55) } else { bit(50) };
        match op.emitter {
            "FaddR" | "FaddI" | "FaddC" | "Fadd32i" | "FmnmxR" | "FmnmxI" | "FmnmxC" => {
                let shift = if full { 8 } else { 0 };
                let x = signed(lhs, bit(46 + shift), bit(48 + shift));
                let y = signed(rhs, bit(49 + shift), bit(45 + shift));
                if op.emitter.starts_with("Fmnmx") {
                    let func = if bit(42) { "max" } else { "min" };
                    Ok(format!("{func}({x}, {y})"))
                } else {
                    Ok(clipped(format!("{x} + {y}"), !full && sat))
                }
            }
            "FmulR" | "FmulI" | "FmulC" | "Fmul32i" => {
                let scale = if full { 0 } else { (raw >> 41) & 7 };
                let x = match scale {
                    0 => lhs.to_string(),
                    1..=6 => {
                        let k =
                            ["0.5f", "0.25f", "0.125f", "8.0f", "4.0f", "2.0f"][scale as usize - 1];
                        format!("({lhs} * {k})")
                    }
                    _ => return Err(UnsupportedEncoding),
                };
                // InstEmit passes the field called NegA to the second operand.
                let y = signed(rhs, false, !full && bit(48));
                Ok(clipped(format!("{x} * {y}"), sat))
            }
            "FfmaR" | "FfmaI" | "FfmaC" | "FfmaRc" | "Ffma32i" => {
                let z = match op.emitter {
                    "Ffma32i" => self.read((raw & RD) as usize)?,
                    "FfmaRc" => self.operand(raw)?,
                    _ => self.read(c)?,
                };
                let shift = if full { 8 } else { 0 };
                let y = signed(rhs, false, bit(48 + shift));
                let z = signed(z, false, bit(49 + shift));
                Ok(clipped(format!("fma({lhs}, {y}, {z})"), sat))
            }
            _ => Err(UnsupportedEncoding),
        }
    }
}
