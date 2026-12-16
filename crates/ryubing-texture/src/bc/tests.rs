use super::Bc::*;
use super::*;

#[test]
fn clipped_edges_keep_only_visible_pixels_and_zero_pad_rows() {
    let block = [0x00, 0xf8, 0x1f, 0, 0xe4, 0xe4, 0xe4, 0xe4];
    let color = Bc1.decode(&block, 3, 1, 12).unwrap();
    assert_eq!(color, [255, 0, 0, 255, 0, 0, 255, 255, 170, 0, 85, 255]);
    let mut alpha = [0u8; 8];
    alpha[0] = 123;
    assert_eq!(
        Bc4.decode(&alpha, 1, 2, 8).unwrap(),
        [123, 0, 0, 0, 123, 0, 0, 0]
    );
    assert_eq!(
        Bc5.decode(&[alpha, alpha].concat(), 1, 1, 4).unwrap(),
        [123, 123, 0, 0]
    );
}

#[test]
fn transparency_and_signed_channels_follow_distinct_rules() {
    let b = [0, 0, 255, 255, 255, 255, 255, 255];
    assert_eq!(Bc1.decode(&b, 1, 1, 4).unwrap(), [0; 4]);
    let mut n = [0u8; 8];
    n[0] = 0x29;
    let bc2 = Bc2.decode(&[n, b].concat(), 2, 1, 8).unwrap();
    assert_eq!(bc2, [170, 170, 170, 153, 170, 170, 170, 34]);
    let sn = [0x80, 0x7f, 0x3e, 0, 0, 0, 0, 0];
    assert_eq!(Bc4Signed.decode(&sn, 2, 1, 4).unwrap(), [0x80, 0x7f, 0, 0]);
    let equal = [16, 16, 0x3e, 0, 0, 0, 0, 0];
    assert_eq!(Bc4.decode(&equal, 2, 1, 4).unwrap(), [0, 255, 0, 0]);
}

#[test]
fn short_excessive_or_overflowing_images_fail_before_allocation() {
    for c in [Bc1, Bc2, Bc3, Bc4, Bc4Signed, Bc5, Bc5Signed] {
        let bytes = c.block_bytes();
        assert!(matches!(
            c.decode(&[0; 7], 4, 4, 1024),
            Err(Error::Short { .. })
        ));
        assert_eq!(
            c.decode(&[0; 32][..bytes + 1], 4, 4, 1024),
            Err(Error::Bounds)
        );
        assert_eq!(
            c.decode(&[0; 16][..bytes], 4, 4, c.decoded_len(4, 4).unwrap() - 1),
            Err(Error::Allocation)
        );
        assert!(c.decode(&[], usize::MAX, usize::MAX, usize::MAX).is_err());
        assert!(c.decode(&[], 0, 1, 1).is_err());
    }
}

#[test]
fn all_visible_channels_match_the_original_decoder_on_77_images() {
    // Running FNV-1a per format over visible bytes only. Row padding in the
    // original pooled buffer is unspecified. Rust explicitly zeroes it.
    let codes = [Bc1, Bc2, Bc3, Bc4, Bc4Signed, Bc5, Bc5Signed];
    let expected = [
        0x9cc6be02f71df7cd,
        0xacca4ac8d968f189,
        0xf5a17ded3230dd46,
        0x4da797ebecf5e824,
        0x8b2d988284a3c446,
        0x3d59d0d2333bed07,
        0xd7c202731e0e271d,
    ];
    let mut visible = 0;
    for (id, c) in codes.into_iter().enumerate() {
        let mut h = 0xcbf29ce484222325_u64;
        for (w, rows) in [
            (1_usize, 1_usize),
            (2, 8),
            (3, 7),
            (4, 4),
            (5, 3),
            (8, 8),
            (17, 13),
            (33, 64),
            (53, 27),
            (256, 128),
            (128, 256),
        ] {
            let mut src = vec![0u8; w.div_ceil(4) * rows.div_ceil(4) * c.block_bytes()];
            let mut state = 0x8abd4371u32 + (w * 1021 + rows * 93 + id * 7) as u32;
            for v in &mut src {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                *v = (state >> 24) as u8;
            }
            let bytes = c.decode(&src, w, rows, 1 << 20).unwrap();
            let stride = c.stride(w).unwrap();
            assert_eq!(bytes.len(), stride * rows);
            for row in bytes.chunks(stride) {
                let (pixels, pad) = row.split_at(w * c.channels());
                assert!(pad.iter().all(|&v| v == 0));
                for &b in pixels {
                    h = (h ^ u64::from(b)).wrapping_mul(0x100000001b3);
                }
                visible += pixels.len();
            }
        }
        assert_eq!(h, expected[id], "{c:?} {h:x}");
    }
    assert_eq!(visible, 1249794);
}
