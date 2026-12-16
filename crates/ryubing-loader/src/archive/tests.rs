//! All fixtures are generated in memory. They contain no commercial data,
//! key files, signed executables, or files read from the machine.
use super::*;
use std::io::Cursor;

fn put32(b: &mut [u8], p: usize, v: u32) {
    b[p..p + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], p: usize, v: u64) {
    b[p..p + 8].copy_from_slice(&v.to_le_bytes());
}
fn hash(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}
fn pfs(files: &[(&str, &[u8])]) -> Vec<u8> {
    let table = 16 + 24 * files.len();
    let mut b = vec![0; table];
    b[..4].copy_from_slice(b"PFS0");
    put32(&mut b, 4, files.len() as u32);
    let mut pos = 0;
    for (i, (name, file)) in files.iter().enumerate() {
        let row = 16 + i * 24;
        let n = b.len() - table;
        put64(&mut b, row, pos);
        put64(&mut b, row + 8, file.len() as u64);
        put32(&mut b, row + 16, n as u32);
        b.extend_from_slice(name.as_bytes());
        b.push(0);
        pos += file.len() as u64;
    }
    let n = b.len() - table;
    put32(&mut b, 8, n as u32);
    for (_, file) in files {
        b.extend_from_slice(file);
    }
    b
}

const ID: u64 = 0x12345000;
fn directory() -> Vec<u8> {
    let mut npdm = vec![0; 0x340];
    npdm[..4].copy_from_slice(b"META");
    npdm[12] = 1;
    npdm[14] = 21;
    put32(&mut npdm, 0x1c, 4096);
    npdm[0x20..0x25].copy_from_slice(b"hello");
    put32(&mut npdm, 0x70, 0x80);
    put32(&mut npdm, 0x74, 0x40);
    put32(&mut npdm, 0x78, 0xc0);
    put32(&mut npdm, 0x7c, 0x280);
    npdm[0x80..0x84].copy_from_slice(b"ACI0");
    put64(&mut npdm, 0x90, ID);
    npdm[0x2c0..0x2c4].copy_from_slice(b"ACID");
    put64(&mut npdm, 0x2d0, ID);
    put64(&mut npdm, 0x2d8, ID);

    let mut main = vec![0; 0x104];
    main[..4].copy_from_slice(b"NSO0");
    for (at, value) in [
        (16, 0x100),
        (24, 4),
        (0x24, 0x1000),
        (0x34, 0x2000),
        (0x3c, 0x1000),
        (0x100, 0xd65f03c0),
    ] {
        put32(&mut main, at, value);
    }
    pfs(&[("main.npdm", &npdm), ("main", &main)])
}
fn refresh_header(b: &mut [u8], index: usize) {
    let p = 0x400 + index * 512;
    let d = hash(&b[p..p + 512]);
    b[0x280 + index * 32..0x2a0 + index * 32].copy_from_slice(&d);
}
fn sample() -> Vec<u8> {
    let dir = directory();
    let mut b = vec![0u8; 0x1a00];
    b[0x200..0x204].copy_from_slice(b"NCA3");
    put64(&mut b, 0x208, 0x1a00);
    put64(&mut b, 0x210, ID);
    for (at, n) in [(0x240, 6), (0x244, 10), (0x250, 10), (0x254, 13)] {
        put32(&mut b, at, n);
    }
    b[0x402..0x405].copy_from_slice(&[1, 2, 1]);
    let mut table = Vec::new();
    for block in dir.chunks(512) {
        table.extend_from_slice(&hash(block));
    }
    b[0x408..0x428].copy_from_slice(&hash(&table));
    put32(&mut b, 0x428, 512);
    put32(&mut b, 0x42c, 2);
    put64(&mut b, 0x438, table.len() as u64);
    put64(&mut b, 0x440, 512);
    put64(&mut b, 0x448, dir.len() as u64);
    b[0xc00..0xc00 + table.len()].copy_from_slice(&table);
    b[0xe00..0xe00 + dir.len()].copy_from_slice(&dir);
    refresh_header(&mut b, 0);

    b[0x602..0x605].copy_from_slice(&[0, 3, 1]);
    b[0x608..0x60c].copy_from_slice(b"IVFC");
    put32(&mut b, 0x60c, 0x20000);
    put32(&mut b, 0x610, 32);
    put32(&mut b, 0x614, 3);
    put64(&mut b, 0x620, 64);
    put32(&mut b, 0x628, 9);
    put64(&mut b, 0x630, 512);
    put64(&mut b, 0x638, 519);
    put32(&mut b, 0x640, 9);
    b[0x17fe..0x1807].copy_from_slice(b"Read this");
    for i in 0..2 {
        let off = 0x1600 + 512 * i;
        let d = hash(&b[off..off + 512]);
        b[0x1400 + i * 32..0x1420 + i * 32].copy_from_slice(&d);
    }
    let root = hash(&b[0x1400..0x1600]);
    b[0x6c8..0x6e8].copy_from_slice(&root);
    refresh_header(&mut b, 1);
    b
}
fn package(archive: &[u8]) -> Cursor<Vec<u8>> {
    Cursor::new(pfs(&[("program.nca", archive)]))
}
#[test]
fn checks_the_directory_and_loads_exefs_with_separate_data() {
    let mut input = package(&sample());
    let dir = Partition::open(&mut input).unwrap();
    let preview = ArchiveSet::open(&mut input, &dir, &[])
        .unwrap()
        .inspect(&mut input)
        .unwrap();
    assert_eq!(preview.name, "hello");
    let image = ProcessImage::game(input, &[]).unwrap();
    assert_eq!(image.modules.len(), 1);
    assert_eq!(image.modules[0].0, "main");
    assert_eq!(image.metadata.as_ref().unwrap().title_id, ID);
    let mut data = image.assets.romfs.unwrap();
    assert_eq!(data.len(), 519);
    assert_eq!(data.read_at(510, 9).unwrap(), b"Read this");
    assert_eq!(data.read_at(514, 5).unwrap(), b" this");
    assert_eq!(data.read_at(519, 0).unwrap(), b"");
    assert!(data.read_at(512, 8).is_err());
    assert!(data.read_at(u64::MAX, 2).is_err());
}
#[test]
fn verifies_each_layer_before_exposing_bytes_to_the_guest() {
    for off in [0x408, 0x426, 0x607, 0xc00, 0xe00, 0x1070, 0x1250] {
        let mut image = sample();
        image[off] ^= 1;
        assert!(
            matches!(
                ProcessImage::game(package(&image), &[]),
                Err(Error::Integrity(_))
            ),
            "offset {off:#x}"
        );
    }
    for off in [0x1400, 0x1600, 0x1802] {
        let mut image = sample();
        image[off] ^= 1;
        let mut data = ProcessImage::game(package(&image), &[])
            .unwrap()
            .assets
            .romfs
            .unwrap();
        if off == 0x1802 {
            assert_eq!(data.read_at(510, 2).unwrap(), b"Re");
        }
        assert!(matches!(data.read_at(510, 9), Err(Error::Integrity(_))));
    }
}
#[test]
fn rejects_incomplete_overlapping_or_disguised_archives() {
    for (where_, v) in [
        (0x240, 1),
        (0x244, 11),
        (0x254, 14),
        (0x250, 9),
        (0x240, u32::MAX),
        (0x428, 1),
        (0x42c, 3),
        (0x440, 32),
        (0x438, 32),
        (0x448, u32::MAX),
        (0x508, 1),
        (0x570, 4),
        (0x578, 1),
        (0x614, 8),
        (0x628, 31),
        (0x630, 0),
        (0x638, u32::MAX),
    ] {
        let mut image = sample();
        put32(&mut image, where_, v);
        refresh_header(&mut image, 0);
        refresh_header(&mut image, 1);
        assert!(
            ProcessImage::game(package(&image), &[]).is_err(),
            "{where_:#x}"
        );
    }
    let b = sample();
    for end in [0, 0x204, 0xbff, 0x1400, b.len() - 1] {
        assert!(ProcessImage::game(package(&b[..end]), &[]).is_err());
    }
    for id in [0, 1, ID + 0x800, ID + 0x1000] {
        let mut b = sample();
        put64(&mut b, 0x210, id);
        assert!(ProcessImage::game(package(&b), &[]).is_err());
    }
    let two = pfs(&[("A.nca", &b), ("B.NCA", &b)]);
    assert!(matches!(
        ProcessImage::game(Cursor::new(two), &[]),
        Err(Error::GameArchives)
    ));
}
#[test]
fn wrong_access_material_and_personal_tickets_stop_before_loading() {
    let mut b = sample();
    b[0x404] = 3;
    refresh_header(&mut b, 0);
    assert!(matches!(
        ProcessImage::game(package(&b), &[]),
        Err(Error::Access)
    ));
    b[0x230] = 1;
    let mut t = vec![0; 0x2c0];
    put32(&mut t, 0, 0x10004);
    t[0x2a0] = 1;
    t[0x281] = 1;
    let mut p = pfs(&[("program.nca", &b), ("A.tik", &t)]);
    assert!(matches!(
        ProcessImage::game(Cursor::new(p), &[]),
        Err(Error::UnsupportedArchive)
    ));
    t[0x281] = 0;
    p = pfs(&[("program.nca", &b), ("A.tik", &t), ("B.tik", &t)]);
    assert!(matches!(
        ProcessImage::game(Cursor::new(p), &[]),
        Err(Error::Invalid("game ticket"))
    ));
    let mut masked = sample();
    masked[0x200] ^= 1;
    let err =
        ProcessImage::game(package(&masked), b"header_key = private-placeholder").unwrap_err();
    assert!(matches!(err, Error::KeyFile));
    assert!(!err.to_string().contains("placeholder"));
}

#[test]
fn synthetic_key_area_and_matching_common_ticket_both_unlock_verified_sections() {
    use aes::{
        Aes128,
        cipher::{Array, BlockCipherEncrypt, KeyInit},
    };
    let mut b = sample();
    // Count up instead of copying any real-world material.
    let wrapping: [u8; 16] = std::array::from_fn(|i| i as u8 + 1);
    let content: [u8; 16] = std::array::from_fn(|i| i as u8 + 33);
    let hex = wrapping
        .iter()
        .map(|n| format!("{n:02x}"))
        .collect::<String>();
    let mut wrapped = Array::from(content);
    Aes128::new(&Array::from(wrapping)).encrypt_block(&mut wrapped);
    b[0x320..0x330].copy_from_slice(&wrapped);
    b[0x206] = 2;
    b[0x220] = 4;
    let ctr = Aes128::new(&Array::from(content));
    for (i, base, end) in [(0, 0xc00, 0x1400), (1, 0x1400, 0x1a00)] {
        let info = 0x400 + i * 512;
        b[info + 4] = 3;
        put64(&mut b, info + 0x140, 0x123457);
        refresh_header(&mut b, i);
        for (nth, chunk) in b[base..end].as_chunks_mut::<16>().0.iter_mut().enumerate() {
            let mut key_stream = [0; 16];
            key_stream[..8].copy_from_slice(&0x123457u64.to_be_bytes());
            key_stream[8..].copy_from_slice(&((base / 16 + nth) as u64).to_be_bytes());
            let mut mask = Array::from(key_stream);
            ctr.encrypt_block(&mut mask);
            for (a, b) in chunk.iter_mut().zip(mask) {
                *a ^= b;
            }
        }
    }
    let area = format!("key_area_key_application_03 = {hex}");
    let mut data = ProcessImage::game(package(&b), area.as_bytes())
        .unwrap()
        .assets
        .romfs
        .unwrap();
    assert_eq!(data.read_at(510, 9).unwrap(), b"Read this");
    assert!(matches!(
        ProcessImage::game(package(&b), area.replace("_03", "_02").as_bytes()),
        Err(Error::Access)
    ));
    b[0x230] = 13;
    b[0x320..0x330].fill(0);
    let mut ticket = vec![0; 0x2c0];
    put32(&mut ticket, 0, 0x10004);
    ticket[0x180..0x190].copy_from_slice(&wrapped);
    let material = format!("titlekek_03 = {hex}");
    let read = |t: &[u8]| {
        ProcessImage::game(
            Cursor::new(pfs(&[("app.nca", &b), ("test.tik", t)])),
            material.as_bytes(),
        )
    };
    ticket[0x2a0] = 9;
    assert!(matches!(read(&ticket), Err(Error::Access)));
    ticket[0x2a0] = 13;
    let image = read(&ticket).unwrap();
    assert_eq!(
        image.assets.romfs.unwrap().read_at(510, 9).unwrap(),
        b"Read this"
    );
}

// Synthetic file built independently with LibHac 0.19.0's RomFsBuilder.
// Reconstruct its layout here to avoid shipping binary test fixtures.
pub(super) fn control_store() -> Vec<u8> {
    let mut b = vec![0; 16_988];
    for (i, v) in [80, 16_896, 12, 16_908, 24, 16_932, 12, 16_944, 44, 512]
        .into_iter()
        .enumerate()
    {
        put64(&mut b, 8 * i, v);
    }
    b[512..527].copy_from_slice(b"Starling garden");
    b[512 + 0x3060..512 + 0x3065].copy_from_slice(b"1.4.2");
    b[512 + 0x3026] = 1;
    put32(&mut b, 512 + 0x302c, 3);
    put64(&mut b, 512 + 0x3038, ID);
    let nil = u32::MAX;
    for (i, v) in [
        0, nil, nil, 0, nil, nil, 0, nil, 0, nil, nil, 0, 0, nil, 0, 0, 0x4000, 0, nil, 12,
    ]
    .into_iter()
    .enumerate()
    {
        put32(&mut b, 16_896 + 4 * i, v);
    }
    b[16_976..].copy_from_slice(b"control.nacp");
    b
}

fn control_archive(id: u64) -> Vec<u8> {
    let data = control_store();
    let size = 0xc00 + 0x1000 + data.len().next_multiple_of(4096);
    let mut b = vec![0; size];
    b[0x200..0x204].copy_from_slice(b"NCA3");
    b[0x205] = 2;
    put64(&mut b, 0x208, size as u64);
    put64(&mut b, 0x210, id);
    put32(&mut b, 0x240, 6);
    put32(&mut b, 0x244, (size / 512) as u32);
    b[0x402..0x405].copy_from_slice(&[0, 3, 1]);
    b[0x408..0x40c].copy_from_slice(b"IVFC");
    put32(&mut b, 0x40c, 0x20000);
    put32(&mut b, 0x410, 32);
    put32(&mut b, 0x414, 3);
    put64(&mut b, 0x420, (data.len().div_ceil(4096) * 32) as u64);
    put32(&mut b, 0x428, 12);
    put64(&mut b, 0x430, 4096);
    put64(&mut b, 0x438, data.len() as u64);
    put32(&mut b, 0x440, 12);
    b[0x1c00..0x1c00 + data.len()].copy_from_slice(&data);
    for i in 0..data.len().div_ceil(4096) {
        let at = 0x1c00 + i * 4096;
        let digest = hash(&b[at..at + 4096]);
        b[0xc00 + 32 * i..0xc20 + 32 * i].copy_from_slice(&digest);
    }
    let root = hash(&b[0xc00..0x1c00]);
    b[0x4c8..0x4e8].copy_from_slice(&root);
    refresh_header(&mut b, 0);
    b
}

#[test]
fn read_only_check_and_process_loading_use_the_same_verified_control_file() {
    let program = sample();
    let control = control_archive(ID);
    let other = control_archive(ID + 0x1000);
    let input = pfs(&[
        ("first.nca", &other),
        ("second.nca", &control),
        ("last.nca", &program),
    ]);
    let mut file = Cursor::new(input);
    let dir = Partition::open(&mut file).unwrap();
    let details = ArchiveSet::open(&mut file, &dir, &[])
        .unwrap()
        .inspect_game(&mut file)
        .unwrap();
    let info = details.control.unwrap();
    assert_eq!(info.english_title.as_deref(), Some("Starling garden"));
    assert_eq!(info.version_text(), Some("1.4.2"));
    assert!(info.switch_locked);
    assert_eq!(info.supported_languages, 3);
    assert_eq!(info.program_id, details.program.title_id);
    let image = ProcessImage::game(file, &[]).unwrap();
    assert_eq!(image.assets.control.as_ref(), Some(&info));
    let mut data = image.assets.romfs.unwrap();
    assert_eq!(data.read_at(510, 9).unwrap(), b"Read this");
}

#[test]
fn unrelated_and_conflicting_game_titles_never_replace_the_base_identity() {
    let program = sample();
    let control = control_archive(ID);
    let other = control_archive(ID + 0x1000);
    let mut file = Cursor::new(pfs(&[("game.nca", &program), ("wrong.nca", &other)]));
    let dir = Partition::open(&mut file).unwrap();
    let details = ArchiveSet::open(&mut file, &dir, &[])
        .unwrap()
        .inspect_game(&mut file)
        .unwrap();
    assert!(details.control.is_none());
    let mut file = Cursor::new(pfs(&[
        ("a.nca", &control),
        ("b.nca", &control),
        ("c.nca", &program),
    ]));
    let dir = Partition::open(&mut file).unwrap();
    assert!(matches!(
        ArchiveSet::open(&mut file, &dir, &[]),
        Err(Error::GameArchives)
    ));
}
#[test]
fn an_altered_title_block_cannot_supply_ui_text() {
    let mut control = control_archive(ID);
    control[0x1e01] ^= 1;
    let mut file = Cursor::new(pfs(&[("a.nca", &control), ("b.nca", &sample())]));
    let dir = Partition::open(&mut file).unwrap();
    let set = ArchiveSet::open(&mut file, &dir, &[]).unwrap();
    assert!(matches!(
        set.inspect_game(&mut file),
        Err(Error::Integrity("game data block"))
    ));
}

#[test]
fn the_file_check_reads_the_main_header_and_rejects_impossible_layouts() {
    let mut plain = Cursor::new(directory());
    let partition = Partition::open(&mut plain).unwrap();
    let base = partition.get("main").unwrap().offset() as usize;
    let metadata = partition.inspect_program(&mut plain).unwrap();
    assert_eq!(metadata.title_id, ID);
    assert_eq!(plain.position(), (base + 256) as u64);
    for (at, value) in [
        (0, 1),
        (0x10, 0xf0),
        (0x18, 0),
        (0x18, 5),
        (0x14, u32::MAX),
        (0xc, 1),
    ] {
        let mut b = directory();
        put32(&mut b, base + at, value);
        assert!(
            partition.inspect_program(&mut Cursor::new(b)).is_err(),
            "header field {at:x}"
        );
    }
    // Both sections would claim the first four stored bytes.
    let mut b = directory();
    put32(&mut b, base + 0x20, 0x100);
    put32(&mut b, base + 0x28, 4);
    assert!(matches!(
        partition.inspect_program(&mut Cursor::new(b)),
        Err(Error::Invalid("overlapping segments"))
    ));
}

#[test]
fn header_check_uses_the_stored_length_of_compressed_code() {
    let mut b = directory();
    let mut source = Cursor::new(&b);
    let p = Partition::open(&mut source).unwrap();
    let offset = p.get("main").unwrap().offset() as usize;
    put32(&mut b, offset + 0xc, 1);
    put32(&mut b, offset + 0x18, 128);
    put32(&mut b, offset + 0x60, 4);
    // The header can be read, but the four bytes are not valid compressed code.
    assert!(p.inspect_program(&mut Cursor::new(&b)).is_ok());
    assert!(ProcessImage::package(&mut Cursor::new(&b)).is_err());
}
