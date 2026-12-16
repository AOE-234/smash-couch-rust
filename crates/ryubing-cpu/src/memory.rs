//! Checked guest-memory interface and integer transfer instructions.
//!
//! Reference files in Ryubing’s ARMeilleure project
//! OpCodeMem*.cs.
//! InstEmitMemory.cs.
//! InstEmitHelper.GetExtendedM, lines 4702–4730.

use super::{Access, Cpu, Outcome, extend, sext};

/// Fallible guest address space.
///
/// Implementations must validate the complete access range.
/// A successful read must initialize every requested byte.
///
/// Guest addresses are opaque integers. The interpreter never converts
/// them to host addresses or pointers.
pub trait Memory {
    type Error;

    fn read(&mut self, address: u64, destination: &mut [u8]) -> Result<(), Self::Error>;

    /// A mapped address must have execute permission before the CPU can fetch from it.
    fn fetch(&mut self, address: u64, destination: &mut [u8]) -> Result<(), Self::Error> {
        self.read(address, destination)
    }

    fn write(&mut self, address: u64, source: &[u8]) -> Result<(), Self::Error>;
}

fn valid_range(address: u64, size: usize) -> bool {
    if size == 0 {
        return true;
    }

    let Ok(last) = u64::try_from(size - 1) else {
        return false;
    };

    address.checked_add(last).is_some()
}

pub(super) fn read<M: Memory + ?Sized>(
    memory: &mut M,
    address: u64,
    bytes: &mut [u8],
    access: Access,
) -> Result<(), Outcome<M::Error>> {
    let size = bytes.len();

    if !valid_range(address, size) {
        return Err(Outcome::AddressFault {
            address,
            access,
            size,
        });
    }

    if access == Access::Fetch {
        memory.fetch(address, bytes)
    } else {
        memory.read(address, bytes)
    }
    .map_err(|error| Outcome::MemoryError {
        address,
        access,
        size,
        error,
    })
}

fn write<M: Memory + ?Sized>(
    memory: &mut M,
    address: u64,
    bytes: &[u8],
) -> Result<(), Outcome<M::Error>> {
    let size = bytes.len();

    if !valid_range(address, size) {
        return Err(Outcome::AddressFault {
            address,
            access: Access::Write,
            size,
        });
    }

    memory
        .write(address, bytes)
        .map_err(|error| Outcome::MemoryError {
            address,
            access: Access::Write,
            size,
            error,
        })
}

fn decode_le(bytes: &[u8]) -> u64 {
    let mut buffer = [0u8; 8];

    for (dst, src) in buffer.iter_mut().zip(bytes.iter()) {
        *dst = *src;
    }

    u64::from_le_bytes(buffer)
}

struct Lanes<'a, M: ?Sized>(&'a mut M);
impl<M: Memory + ?Sized> ryubing_cpu_transfers::Memory for Lanes<'_, M> {
    type Fault = Outcome<M::Error>;
    fn read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Self::Fault> {
        read(self.0, address, bytes, Access::Read)
    }
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Self::Fault> {
        write(self.0, address, bytes)
    }
}

impl Cpu {
    pub(super) fn transfer<M: Memory + ?Sized>(
        &mut self,
        memory: &mut M,
        op: u32,
    ) -> Result<bool, Outcome<M::Error>> {
        use ryubing_cpu_transfers::Error as LaneError;
        // Route vector forms and exclusive loads/stores before the scalar decoder.
        // Multi-register transfers retain their precise address and fault kind.
        match ryubing_cpu_transfers::execute(
            op,
            self.pc,
            &mut self.x,
            &mut self.sp,
            &mut self.vectors,
            &mut Lanes(memory),
        ) {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(LaneError::Memory(fault)) => return Err(fault),
            Err(
                LaneError::Misaligned { address, bytes }
                | LaneError::AddressOverflow { address, bytes },
            ) => {
                let literal = (op >> 24) & 0x3f == 0x1c;
                let access = if literal || op & (1 << 22) != 0 {
                    Access::Read
                } else {
                    Access::Write
                };
                return Err(Outcome::AddressFault {
                    address,
                    access,
                    size: bytes,
                });
            }
            Err(LaneError::InvalidEncoding(_) | LaneError::UnsupportedAtomic(_)) => {
                return Ok(false);
            }
        }
        // LDR literal and LDRSW literal. Exclude SIMD forms.

        if op & 0x3f00_0000 == 0x1800_0000 {
            let opc = op >> 30;

            if opc == 3 {
                // PRFM is outside this interpreter subset.
                return Ok(false);
            }

            let rt = op & 31;
            let offset = sext(u64::from((op >> 5) & 0x7ffff), 19) << 2;
            let address = self.pc.wrapping_add(offset);
            let size = if opc == 1 { 8 } else { 4 };
            let mut bytes = [0u8; 8];

            read(memory, address, &mut bytes[..size], Access::Read)?;

            let value = u64::from_le_bytes(bytes);

            self.put(rt, if opc == 2 { sext(value, 32) } else { value }, 64);

            return Ok(true);
        }

        // Integer pair transfer. V must be zero.
        if op & 0x3e00_0000 == 0x2800_0000 {
            return self.pair(memory, op);
        }

        // Scalar integer transfers, including register offsets.
        if op & 0x3e00_0000 != 0x3800_0000 {
            return Ok(false);
        }

        let size_log = op >> 30;
        let size = 1usize << size_log;
        let opc = (op >> 22) & 3;
        let rn = (op >> 5) & 31;
        let rt = op & 31;
        let base = self.base(rn);

        let load = opc != 0;
        let signed = opc >= 2;

        // Signed byte and halfword loads can target W or X.
        // Signed word loads target X. Opc=2,size=3 denotes prefetch.
        if (opc == 2 && size_log == 3) || (opc == 3 && size_log >= 2) {
            return Ok(false);
        }

        let mut writeback = None;

        let address = if op & (1 << 24) != 0 {
            // Unsigned scaled immediate.
            let offset = u64::from((op >> 10) & 0xfff) << size_log;
            base.wrapping_add(offset)
        } else if op & (1 << 21) != 0 {
            // Register offset.
            if (op >> 10) & 3 != 2 {
                return Ok(false);
            }

            let option = (op >> 13) & 7;

            if option & 2 == 0 {
                return Ok(false);
            }

            let rm = (op >> 16) & 31;
            let mut offset = extend(self.zr(rm), option);

            if op & (1 << 12) != 0 {
                offset <<= size_log;
            }

            base.wrapping_add(offset)
        } else {
            // Signed imm9. Modes 0 and 2 have no writeback.
            let mode = (op >> 10) & 3;
            let offset = sext(u64::from((op >> 12) & 0x1ff), 9);
            let adjusted = base.wrapping_add(offset);

            if mode == 1 || mode == 3 {
                if rn != 31 && rn == rt {
                    return Ok(false);
                }

                writeback = Some(adjusted);
            }

            if mode == 1 { base } else { adjusted }
        };

        if load {
            let mut bytes = [0u8; 8];

            read(memory, address, &mut bytes[..size], Access::Read)?;

            let raw = u64::from_le_bytes(bytes);
            let value = if signed {
                sext(raw, 8u32 << size_log)
            } else {
                raw
            };

            let destination_width = if opc == 3 { 32 } else { 64 };
            self.put(rt, value, destination_width);
        } else {
            let bytes = self.zr(rt).to_le_bytes();
            write(memory, address, &bytes[..size])?;
        }

        if let Some(value) = writeback {
            self.put_base(rn, value, 64);
        }

        Ok(true)
    }

    fn pair<M: Memory + ?Sized>(
        &mut self,
        memory: &mut M,
        op: u32,
    ) -> Result<bool, Outcome<M::Error>> {
        let opc = op >> 30;
        let load = op & (1 << 22) != 0;
        let mode = (op >> 23) & 3;

        if opc == 3 || (opc == 1 && !load) {
            return Ok(false);
        }

        // Non-temporal signed pair has no defined LDPSW form.
        if opc == 1 && mode == 0 {
            return Ok(false);
        }

        let size_log = if opc == 2 { 3u32 } else { 2u32 };
        let size = 1usize << size_log;
        let total = size * 2;

        let rn = (op >> 5) & 31;
        let rt = op & 31;
        let rt2 = (op >> 10) & 31;
        let writeback = mode == 1 || mode == 3;

        if load && rt == rt2 {
            return Ok(false);
        }

        if writeback && rn != 31 && (rn == rt || rn == rt2) {
            return Ok(false);
        }

        let base = self.base(rn);
        let offset = sext(u64::from((op >> 15) & 0x7f), 7) << size_log;
        let adjusted = base.wrapping_add(offset);
        let address = if mode == 1 { base } else { adjusted };

        // The largest integer pair occupies sixteen bytes.
        let mut bytes = [0u8; 16];

        if load {
            read(memory, address, &mut bytes[..total], Access::Read)?;

            let mut first = decode_le(&bytes[..size]);
            let mut second = decode_le(&bytes[size..total]);

            if opc == 1 {
                first = sext(first, 32);
                second = sext(second, 32);
            }

            // Commit only after both values have been read.
            self.put(rt, first, 64);
            self.put(rt2, second, 64);
        } else {
            let first = self.zr(rt).to_le_bytes();
            let second = self.zr(rt2).to_le_bytes();

            bytes[..size].copy_from_slice(&first[..size]);
            bytes[size..total].copy_from_slice(&second[..size]);

            write(memory, address, &bytes[..total])?;
        }

        if writeback {
            self.put_base(rn, adjusted, 64);
        }

        Ok(true)
    }
}
