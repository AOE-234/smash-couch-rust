use super::*;
use pixel::*;

#[test]
fn lanes_and_fixed_pitch() -> Result<()> {
    let l = Texture::new(65, 9, 1).pitched(80)?;
    let m = l.mip(0)?;

    assert_eq!(m.byte_offset(16, 1, 0)?, 48);
    assert_eq!(m.offset(32, 2, 0)?, 320);
    assert_eq!(m.offset(64, 8, 0)?, 1536);

    let mut host = vec![0; 720];
    host[704] = 73;

    let guest = l.swizzle(&host)?;

    assert_eq!(guest[1536], 73);
    assert_eq!(l.unswizzle(&guest)?, host);

    Ok(())
}

#[test]
fn tile_mips_and_layer_gap() -> Result<()> {
    let t = Texture {
        layers: 2,
        levels: 2,
        tile_x: 2,
        gpu_layer_size: 8192,
        ..Texture::new(129, 9, 1)
    };

    let l = t.layout()?;

    assert_eq!(l.mip(0)?.level_size(), 4096);

    assert_eq!(l.bases(1, 1, 0)?, (12288, 132 * 9 * 2 + 64 * 4));

    assert_eq!(l.guest_size(), 8192 + 5120);
    assert_eq!(l.find_view(12288), Some((1, 1, 0)));
    assert_eq!(l.find_view(6144), None);

    Ok(())
}

#[test]
fn volume_and_partial_blocks() -> Result<()> {
    for bpp in [1, 2, 4, 8, 12, 16] {
        let t = Texture {
            depth: 7,
            gob_y: 4,
            gob_z: 4,
            levels: 4,
            layers: 2,
            block_width: 4,
            block_height: 4,
            ..Texture::new(77, 65, bpp)
        };

        let l = t.slices(5)?;

        assert_eq!(l.mip(0)?.blocks(), (20, 17, 7));
        assert_eq!(l.mip(2)?.gobs(), (1, 2));

        let mut host = vec![0; l.host_size()];

        for (i, m) in l.levels.iter().enumerate() {
            for a in 0..2 {
                for z in 0..m.slices {
                    let (g, h) = l.bases(i, a, z)?;

                    assert_eq!(l.find_view(g), Some((i, a, z)));

                    for y in 0..m.h {
                        for x in 0..m.row {
                            let k = h + y * m.stride + x;
                            host[k] = k as u8;
                        }
                    }
                }
            }
        }

        assert_eq!(l.unswizzle(&l.swizzle(&host)?)?, host);
    }

    Ok(())
}

#[test]
fn split_pixel_and_trimmed_depth() -> Result<()> {
    let l = Texture {
        depth: 3,
        gob_z: 4,
        ..Texture::new(6, 1, 12)
    }
    .layout()?;

    assert_eq!(l.guest_size(), 3584);
    assert_eq!(l.mip(0)?.rectangle(1, 0, 0, 1, 1)?, 12..40);

    let host: Vec<u8> = (0..216).collect();
    let g = l.swizzle(&host)?;

    assert_eq!(g[32], 16);
    assert_eq!(g[3072], 208);
    assert_eq!(l.unswizzle(&g)?, host);

    Ok(())
}

#[test]
fn strided_and_pixels() -> Result<()> {
    let t = Texture::new(2, 2, 1);
    let data = t.from_strided(&[1, 2, 9, 3, 4], 3, 2)?;

    assert_eq!(t.to_strided(&data, 3)?, [1, 2, 0, 3, 4, 0]);

    assert_eq!(linear_offset(1, 2, -8, 2)?, -14);

    assert_eq!(
        r4g4_to_r4g4b4a4(&[17, 9, 9, 9], 1)?,
        [17, 0, 0, 0, 0, 0, 0, 0]
    );

    assert_eq!(
        &r5g6b5_to_rgba8(&[224, 7, 0, 0], 1)?[..4],
        &[0, 255, 0, 255]
    );

    assert_eq!(
        r5g5b5_to_rgba8(&[31, 0, 0, 128], 2, false)?,
        [255, 0, 0, 0, 0, 0, 0, 255]
    );

    assert_eq!(r5g5b5_to_rgba8(&[0; 4], 2, true)?[3], 255);

    assert_eq!(
        &a1b5g5r5_to_rgba8(&[0, 128, 0, 0], 1)?[..4],
        &[132, 0, 0, 255]
    );

    assert_eq!(
        &r4g4b4a4_to_rgba8(&[0x21, 0x43, 0, 0], 1)?[..4],
        &[17, 34, 51, 68]
    );

    Ok(())
}

#[test]
fn hostile_inputs() -> Result<()> {
    let t = Texture::new(1, 1, 4);

    for bad in [
        Texture { width: 0, ..t },
        Texture {
            block_height: 0,
            ..t
        },
        Texture { gob_y: 3, ..t },
        Texture { bpp: 3, ..t },
        Texture {
            layers: usize::MAX,
            ..t
        },
        Texture {
            width: usize::MAX,
            ..t
        },
        Texture { levels: 33, ..t },
        Texture { tile_x: 0, ..t },
    ] {
        assert!(bad.layout().is_err());
    }

    let l = t.layout()?;
    let mut out = [7; 512];

    assert!(l.swizzle_into(&[0; 3], &mut out).is_err());
    assert_eq!(out, [7; 512]);

    assert!(l.unswizzle(&out[..511]).is_err());
    assert!(l.unswizzle_into(&out, &mut [0; 3]).is_err());

    assert!(l.mip(0)?.offset(usize::MAX, 0, 0).is_err());

    assert!(t.slices(2).is_err());
    assert!(t.pitched(3).is_err());
    assert!(r5g6b5_to_rgba8(&[0; 3], 1).is_err());
    assert!(r4g4_to_r4g4b4a4(&[], 0).is_err());

    assert!(copy_rows(&[], usize::MAX, &mut [], 4, 4, 2).is_err());

    Ok(())
}
