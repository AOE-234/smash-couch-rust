#![forbid(unsafe_code)]
// SPDX-License-Identifier: MIT
// Copyright (c) Ryujinx Team and Contributors

//! Translation of Decoders/InstTable.cs, InstOp.cs and InstProps.cs.
//! Decode the high 14 bits in constant time. A more specific registration
//! wins. For equal specificity the first registration stays in the table.
mod table;
use table::PATTERNS;
const SIZE: usize = 1 << 14;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub address: u64,
    pub raw: u64,
    pub name: &'static str,
    pub emitter: &'static str,
    pub props: u16,
}
impl Decoded {
    /// Signed 24-bit displacement relative to the following instruction.
    pub fn absolute_address(self) -> u64 {
        let delta = (((self.raw >> 20) as i32) << 8) >> 8;
        self.address
            .wrapping_add(8)
            .wrapping_add_signed(i64::from(delta))
    }
}
struct Pattern(u16, u16, &'static str, &'static str, u16);

const fn build() -> [u16; SIZE] {
    let mut lookup = [0u16; SIZE];
    let mut i = 0;
    while i < PATTERNS.len() {
        let p = &PATTERNS[i];
        let mut suffix = p.1;
        loop {
            let index = (p.0 | suffix) as usize;
            let prev = lookup[index] as usize;
            if prev == 0 || PATTERNS[prev - 1].1.count_ones() > p.1.count_ones() {
                lookup[index] = (i + 1) as u16;
            }
            if suffix == 0 {
                break;
            }
            suffix = (suffix - 1) & p.1;
        }
        i += 1;
    }
    lookup
}
static LOOKUP: [u16; SIZE] = build();
pub fn decode(address: u64, raw: u64) -> Option<Decoded> {
    let index = usize::from(LOOKUP[(raw >> 50) as usize]);
    let p = PATTERNS.get(index.checked_sub(1)?)?;
    Some(Decoded {
        address,
        raw,
        name: p.2,
        emitter: p.3,
        props: p.4,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_prefixes_match_the_reference_decoder() {
        // Computed by independently scanning the C# rules for each prefix,
        // preserving the original declaration order on a tie.
        let mut hash = 0xcbf29ce484222325u64;
        for prefix in 0..SIZE {
            let op = decode(0, (prefix as u64) << 50);
            let (name, emitter, props) =
                op.map_or(("", "", 0), |op| (op.name, op.emitter, op.props));
            for byte in name
                .bytes()
                .chain([0])
                .chain(emitter.bytes())
                .chain([0])
                .chain(props.to_le_bytes())
            {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
            }
        }
        assert_eq!(hash, table::REFERENCE);
    }
    #[test]
    fn relative_branch_moves_from_the_next_slot() {
        let op = decode(0x28, 0xe240_0000_0000_0000 | (0x00ff_ffe0 << 20)).unwrap();
        assert_eq!((op.name, op.absolute_address()), ("Bra", 0x10));
        assert_eq!(decode(0, 0xe300_0000_0007_000f).unwrap().name, "Exit");
        assert_eq!(decode(0, 0x0100_0000_0000_0000).unwrap().emitter, "Mov32i");
    }
}
