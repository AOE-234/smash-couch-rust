//! ExeFS ordering and process metadata from ProcessConst, ProcessLoader,
//! Npdm, Aci0, Acid, ServiceAccessControl and KernelAccessControl.
use crate::{
    Error, Executable, FORMAT, Kind, LIMIT, Partition, Result, field, partition::MAX_MODULE, span,
    u32le, u64le,
};
use std::{
    collections::BTreeMap,
    io::{Read, Seek},
};

pub const EXEFS_ORDER: [&str; 13] = [
    "rtld", "main", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "subsdk4", "subsdk5", "subsdk6",
    "subsdk7", "subsdk8", "subsdk9", "sdk",
];
const MAX_PROCESS: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ProcessMetadata {
    pub name: String,
    pub title_id: u64,
    pub priority: u8,
    pub default_core: u8,
    pub flags: u8,
    pub version: u32,
    pub stack_size: u32,
    /// NPDM META system resource bytes, before granularity is applied.
    pub system_resource_size: u32,
    pub capabilities: Vec<u32>,
    pub services: BTreeMap<String, bool>,
    pub filesystem_permissions: u64,
}
impl ProcessMetadata {
    /// Extract process requirements only. These fields do not authenticate a
    /// publisher or grant a guest any access to the host.
    pub fn parse(file: &[u8]) -> Result<Self> {
        let header = span(file, 0, 0x80)?;
        if &header[..4] != b"META" {
            return Err(Error::Invalid("process signature"));
        }
        let aci = sub(file, 0x70)?;
        let acid = sub(file, 0x78)?;
        if aci.get(..4) != Some(b"ACI0") || acid.get(0x200..0x204) != Some(b"ACID") {
            return Err(Error::Invalid("process access table"));
        }
        let title_id = u64le(aci, 0x10)?;
        if !(u64le(acid, 0x210)?..=u64le(acid, 0x218)?).contains(&title_id) {
            return Err(Error::Invalid("title range"));
        }
        let fs = sub(aci, 0x20)?;
        let filesystem_permissions = if fs.is_empty() { 0 } else { u64le(fs, 4)? };
        let svc = sub(aci, 0x28)?;
        let kernel = sub(aci, 0x30)?;
        if kernel.len() > 4096 || !kernel.len().is_multiple_of(4) || svc.len() > 16384 {
            return Err(Error::Invalid("permissions list"));
        }
        let mut services = BTreeMap::new();
        let mut pos = 0;
        while pos < svc.len() {
            let c = svc[pos];
            pos += 1;
            if c == 0 && svc[pos..].iter().all(|b| *b == 0) {
                break;
            }
            let n = ((c & 7) + 1) as usize;
            let name = span(svc, pos, n)?;
            if !name.iter().all(u8::is_ascii_graphic) {
                return Err(Error::Invalid("service name"));
            }
            services.insert(field(name)?.to_owned(), c & 0x80 != 0);
            pos += n;
        }
        let capabilities = kernel
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| u32le(b, 0))
            .collect::<Result<_>>()?;
        let stack_size = u32le(file, 0x1c)?;
        if header[14] > 63 || header[15] > 3 || stack_size == 0 || stack_size > 64 * 1024 * 1024 {
            return Err(Error::Invalid("initial thread"));
        }
        Ok(Self {
            name: field(&header[0x20..0x30])?.to_owned(),
            title_id,
            priority: header[14],
            default_core: header[15],
            flags: header[12],
            system_resource_size: u32le(file, 0x14)?,
            version: u32le(file, 0x18)?,
            stack_size,
            capabilities,
            services,
            filesystem_permissions,
        })
    }
    pub fn is_64_bit(&self) -> bool {
        self.flags & 1 != 0
    }
}
fn sub(data: &[u8], row: usize) -> Result<&[u8]> {
    span(
        data,
        u32le(data, row)? as usize,
        u32le(data, row + 4)? as usize,
    )
}
impl Partition {
    /// Read process settings and the fixed main header only. This cannot
    /// establish that the program will run or verify unused program data.
    pub fn inspect_program(&self, stream: &mut (impl Read + Seek)) -> Result<ProcessMetadata> {
        if self.has_archives() {
            return Err(Error::GameArchives);
        }
        let entry = self
            .get("main.npdm")
            .ok_or(Error::Invalid("program settings"))?;
        entry.verify_region(stream)?;
        let metadata = ProcessMetadata::parse(&entry.read_bounded(stream, 0x40000)?)?;
        if !metadata.is_64_bit() {
            return Err(Error::Unsupported);
        }
        let main = self.get("main").ok_or(Error::Invalid("main program"))?;
        main.verify_region(stream)?;
        let mut header = [0; 256];
        main.read_at(stream, 0, &mut header)?;
        crate::executable::inspect_nso(&header, main.size())?;
        Ok(metadata)
    }
}

#[derive(Debug)]
pub struct ProcessImage {
    pub assets: crate::Assets,
    pub metadata: Option<ProcessMetadata>,
    pub modules: Vec<(String, Executable)>,
}
impl ProcessImage {
    pub fn standalone(data: &[u8]) -> Result<Self> {
        let image = Executable::parse(data)?;
        let name = image
            .kip
            .as_ref()
            .map(|k| k.name.as_str())
            .unwrap_or("main")
            .to_owned();
        Ok(Self {
            assets: if image.kind == Kind::Nro {
                crate::Assets::nro(data)?
            } else {
                crate::Assets::default()
            },
            metadata: None,
            modules: vec![(name, image)],
        })
    }
    /// Read a plain ExeFS package. The game entry point also handles
    /// archives and prevents recursive package interpretation.
    pub fn package(stream: &mut (impl Read + Seek)) -> Result<Self> {
        let dir = Partition::open(stream)?;
        if dir.has_archives() {
            return Err(Error::GameArchives);
        }
        let meta = dir.get("main.npdm").ok_or(Error::Unsupported)?;
        meta.verify_region(stream)?;
        let metadata = ProcessMetadata::parse(&meta.read_bounded(stream, 0x40000)?)?;
        if !metadata.is_64_bit() {
            return Err(Error::Unsupported);
        }
        if dir.get("main").is_none() {
            return Err(Error::Invalid("main program"));
        }
        let mut modules = Vec::new();
        let mut budget = MAX_PROCESS;
        for name in EXEFS_ORDER {
            if let Some(entry) = dir.get(name) {
                entry.verify_region(stream)?;
                let data = entry.read_bounded(stream, MAX_MODULE)?;
                let image = Executable::parse_limited(&data, budget)?;
                if image.kind != Kind::Nso {
                    return Err(FORMAT);
                }
                budget = budget.checked_sub(image.storage_bytes()).ok_or(LIMIT)?;
                modules.push((name.to_owned(), image));
            }
        }
        Ok(Self {
            assets: crate::Assets::default(),
            metadata: Some(metadata),
            modules,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    fn word(b: &mut [u8], p: usize, n: u32) {
        b[p..p + 4].copy_from_slice(&n.to_le_bytes())
    }
    fn executable() -> Vec<u8> {
        let mut n = vec![0; 0x104];
        n[..4].copy_from_slice(b"NSO0");
        word(&mut n, 16, 0x100);
        word(&mut n, 24, 4);
        word(&mut n, 0x24, 0x1000);
        word(&mut n, 0x34, 0x2000);
        word(&mut n, 0x3c, 0x1000);
        word(&mut n, 0x100, 0xd65f03c0);
        n
    }
    #[test]
    fn minimal_nso() {
        let n = executable();
        let exe = Executable::parse(&n).unwrap();
        assert_eq!(exe.footprint(), 0x3000);
        assert_eq!(exe.text.data, [0xc0, 3, 0x5f, 0xd6]);
        for i in 0..n.len() {
            assert!(Executable::parse(&n[..i]).is_err())
        }
    }
    #[test]
    fn invalid_optional_metadata() {
        let mut n = executable();
        word(&mut n, 0x1c, 0x200);
        word(&mut n, 0x2c, 1);
        assert!(Executable::parse(&n).is_err());
        let mut n = vec![0; 0x80];
        n[16..20].copy_from_slice(b"NRO0");
        word(&mut n, 0x18, 0x80);
        word(&mut n, 0x24, 0x80);
        assert_eq!(Executable::parse(&n).unwrap().mod0_offset, None);
        word(&mut n, 4, 0x78);
        assert!(Executable::parse(&n).is_err());
        word(&mut n, 4, 0x50);
        n[0x50..0x54].copy_from_slice(b"MOD0");
        assert_eq!(Executable::parse(&n).unwrap().mod0_offset, Some(0x50));
        word(&mut n, 0x54, 0x5000);
        assert!(Executable::parse(&n).is_err());
    }
    #[test]
    fn bad_nso_hash() {
        let mut n = executable();
        word(&mut n, 12, 8);
        assert!(matches!(Executable::parse(&n), Err(Error::Integrity(_))))
    }
    #[test]
    fn nro_keeps_bss_and_optional_assets_separate() {
        let mut n = vec![0; 0x90];
        n[16..20].copy_from_slice(b"NRO0");
        word(&mut n, 24, 0x80);
        word(&mut n, 0x24, 0x80);
        word(&mut n, 0x30, 0x80);
        word(&mut n, 0x38, 32);
        assert_eq!(Executable::parse(&n).unwrap().bss_offset, 0x80);
        word(&mut n, 0x24, 0x90);
        assert!(Executable::parse(&n).is_err());
    }
    fn package(name: &str) -> Vec<u8> {
        let mut d = vec![0; 16 + 24 + name.len() + 1 + 4];
        d[..4].copy_from_slice(b"PFS0");
        word(&mut d, 4, 1);
        word(&mut d, 8, name.len() as u32 + 1);
        word(&mut d, 24, 4);
        d[40..40 + name.len()].copy_from_slice(name.as_bytes());
        d
    }
    #[test]
    fn retail_stops_before_execution() {
        let mut p = Cursor::new(package("demo.nca"));
        assert!(matches!(
            ProcessImage::package(&mut p),
            Err(Error::GameArchives)
        ));
    }
    #[test]
    fn no_host_paths_or_past_end_reads() {
        for name in ["..", "a/b", "/x", "a\\b", ""] {
            assert!(Partition::open(&mut Cursor::new(package(name))).is_err())
        }
        let mut p = Cursor::new(package("main"));
        let d = Partition::open(&mut p).unwrap();
        let entry = d.get("main").unwrap();
        assert!(entry.read_at(&mut p, 3, &mut [0; 2]).is_err());
        assert!(entry.read_at(&mut p, u64::MAX, &mut [0; 4]).is_err());
    }
}
