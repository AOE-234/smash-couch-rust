use super::*;
use crate::archive::tests::control_store;
use sha2::{Digest, Sha256};
fn inspect(store: &[u8]) -> Result<Control> {
    let data = read_root(store.len() as u64, |at, out| {
        out.copy_from_slice(span(store, at as usize, out.len())?);
        Ok(())
    })?;
    Control::parse(&data)
}
fn write32(b: &mut [u8], offset: usize, value: u32) {
    b[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

#[test]
fn fixture_matches_a_real_romfs_builder() {
    let data = control_store();
    assert_eq!(
        format!("{:x}", Sha256::digest(&data)),
        "c397f82488ccd18aae9f7bf75c6c8e95d0ef0dfbf9f2bbcc145785e1d786e597"
    );
    let info = inspect(&data).unwrap();
    assert_eq!(info.english_title.as_deref(), Some("Starling garden"));
    assert_eq!(info.version_text(), Some("1.4.2"));
    assert_eq!(hash(0, b"control.nacp") % 3, 2);
}
#[test]
fn the_short_header_uses_four_byte_offsets() {
    let mut data = control_store();
    let words = [40, 16_896, 12, 16_908, 24, 16_932, 12, 16_944, 44, 512];
    for (i, n) in words.into_iter().enumerate() {
        write32(&mut data, i * 4, n);
    }
    assert_eq!(inspect(&data).unwrap().version_text(), Some("1.4.2"));
}

#[test]
fn only_the_root_entry_can_match_and_bucket_cycles_are_rejected() {
    let original = control_store();
    for (offset, value) in [
        (0, 81),
        (8, 0),
        (16, 0),
        (24, 16_896),
        (32, 4),
        (40, u32::MAX),
        (48, 2),
        (56, 1),
        (64, 0x100004),
        (72, 16_932),
        (16_908, 100),
        (16_928, 1),
        (16_940, 1),
        (16_940, u32::MAX),
        (16_944, 24),
        (16_952, u32::MAX),
        (16_956, u32::MAX),
        (16_960, 0x4001),
        (16_968, 0),
        (16_972, 13),
        (16_972, 0),
    ] {
        let mut bad = original.clone();
        write32(&mut bad, offset, value);
        assert!(inspect(&bad).is_err(), "accepted {offset} -> {value}");
    }
    for end in [0, 39, 79, 80, 512, 16_895, 16_944, 16_987] {
        assert!(inspect(&original[..end]).is_err());
    }
}

#[test]
fn collisions_follow_the_file_hash_chain_and_reject_duplicate_claims() {
    let mut data = control_store();
    let pos = data.len();
    data.extend_from_within(16_944..);
    write32(&mut data, 64, 88);
    write32(&mut data, 16_940, 44);
    write32(&mut data, pos + 24, 0);
    assert!(inspect(&data).is_err());
    let parent = (1..128).find(|&n| hash(n, FILE) % 3 == 2).unwrap();
    write32(&mut data, pos, parent);
    assert_eq!(inspect(&data).unwrap().version_text(), Some("1.4.2"));
    write32(&mut data, 16_968, 44);
    assert!(inspect(&data).is_err());
}
