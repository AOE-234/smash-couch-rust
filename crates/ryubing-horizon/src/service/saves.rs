//! Per-application save services. Guest paths are interpreted inside a
//! virtual directory. The storage provider sees only a typed title/account
//! identifier and a checked snapshot, never a guest file name.
use super::*;
use crate::Process;
use ryubing_fs::{
    self as fs, DirectoryFilter, EntryType, FileMode,
    snapshot::{Location, Store, Volume},
};
use ryubing_ipc::{BufferMode, Descriptors};

const BAD: u32 = (6001 << 9) | 2;
const MISSING: u32 = (1 << 9) | 2;
const ENTRY: usize = 0x310; // LibHac Fs.DirectoryEntry
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Endpoint {
    Root(Location),
    File(Location, fs::FileId),
    Directory(Location, fs::DirectoryId, bool),
}
use Endpoint::*;

impl Endpoint {
    fn location(self) -> Location {
        match self {
            Root(k) | File(k, _) | Directory(k, ..) => k,
        }
    }
    pub(super) fn size(self, cmd: u32) -> Result<usize> {
        Ok(match (self, cmd) {
            (Root(_), 0) => 16,
            (Root(_), 8 | 9) => 4,
            (Root(_), 1..=7 | 10..=13) => 0,
            (File(..), 0 | 1) => 24,
            (File(..), 2 | 4) => 0,
            (File(..), 3) => 8,
            (Directory(..), 0 | 1) => 0,
            _ => return Err(Error::Service("save data", cmd)),
        })
    }
    pub(super) fn returns_object(self, cmd: u32) -> bool {
        matches!((self, cmd), (Root(_), 8 | 9))
    }
    pub(super) fn layout(self, cmd: u32, d: &Descriptors) -> bool {
        let (paths, send, receive) = match (self, cmd) {
            (Root(_), 5 | 6) => (2, 0, 0),
            (Root(_), 0..=4 | 7..=9 | 11..=13) => (1, 0, 0),
            (File(..) | Directory(..), 0) => (0, 0, 1),
            (File(..), 1) => (0, 1, 0),
            _ => (0, 0, 0),
        };
        d.statics.len() == paths
            && d.send.len() == send
            && d.receive.len() == receive
            && d.exchange.is_empty()
            && d.receive_list.entries().is_empty()
            && d.statics.iter().enumerate().all(|(i, p)| {
                p.address != 0 && p.index == i as u16 && p.size == fs::PATH_BYTES as u64
            })
            && d.send
                .iter()
                .chain(&d.receive)
                .all(|d| d.mode == BufferMode::Normal)
    }
}
#[derive(Default)]
pub(crate) struct Saves {
    store: Option<Box<dyn Store>>,
    // At most one account and one device image per authenticated process.
    mounted: BTreeMap<Location, Volume>,
}
impl Process {
    pub fn install_save_store(&mut self, store: Box<dyn Store>) -> Result<()> {
        let saves = &mut self.services.saves;
        if saves.store.is_some() || !saves.mounted.is_empty() {
            return Err(Error::Resource);
        }
        saves.store = Some(store);
        Ok(())
    }
}
fn failure(code: u32) -> Answer {
    Answer {
        code,
        ..Default::default()
    }
}
fn answer(result: fs::Result<Answer>) -> Answer {
    result.unwrap_or_else(|e| failure(e.known_guest_code().unwrap_or(BAD)))
}
fn path(call: &mut Call<'_>, index: usize) -> Result<fs::Result<String>> {
    let raw = call.input(index, fs::PATH_BYTES)?.ok_or(Error::Ipc)?;
    let field = raw.as_slice().try_into().map_err(|_| Error::Ipc)?;
    Ok(fs::decode_path(field).map(str::to_owned))
}
fn location(data: &[u8; 72], title: u64, user: [u8; 16]) -> Option<Location> {
    // OpenSaveDataFileSystem takes a space followed by a 64-byte attribute.
    // The requested program ID may be zero to select the current process.
    let space = u64::from_le_bytes(data[0..8].try_into().ok()?);
    let id = u64::from_le_bytes(data[8..16].try_into().ok()?);
    if space != 1
        || (id != 0 && id != title)
        || data[32..40] != [0; 8]
        || data[41..].iter().any(|v| *v != 0)
    {
        return None;
    }
    match data[40] {
        1 if data[16..32] == user => Location::account(title, user).ok(),
        3 if data[16..32] == [0; 16] => Location::device(title).ok(),
        _ => None,
    }
}
impl Services {
    pub(super) fn mount_save(&mut self, call: &Call<'_>) -> Result<Answer> {
        if !self.storage.initialized {
            return Ok(failure(BAD));
        }
        let Some(key) = location(
            &call.fixed()?,
            self.applet.program_id.unwrap_or(0),
            self.account.user_id(),
        ) else {
            return Ok(failure(MISSING));
        };
        let Some(store) = &self.saves.store else {
            return Ok(failure(MISSING));
        };
        if let std::collections::btree_map::Entry::Vacant(slot) = self.saves.mounted.entry(key) {
            let Ok(volume) = Volume::open(key, store.as_ref()) else {
                return Ok(failure(BAD));
            };
            slot.insert(volume);
        }
        Ok(Answer::child(Service::Save(Root(key))))
    }

    pub(super) fn close_save(&mut self, objects: &Handles<Object>, endpoint: Endpoint) {
        let key = endpoint.location();
        let Some(vol) = self.saves.mounted.get_mut(&key) else {
            return;
        };
        match endpoint {
            File(_, id) => {
                let _ = vol.fs.close_file(id);
            }
            Directory(_, id, _) => {
                let _ = vol.fs.close_directory(id);
            }
            Root(_) => {}
        }
        let same = |s: &Service| matches!(s,Service::Save(e) if e.location()==key);
        let live = objects.values().any(|obj| match obj {
            Object::Channel(s) => same(s),
            Object::Domain(domain) => domain.borrow().services.values().any(same),
            _ => false,
        });
        // Only explicit Commit makes an image durable. Uncommitted changes
        // disappear when the final guest handle to this mount goes away.
        if !live {
            self.saves.mounted.remove(&key);
        }
    }

    pub(super) fn save(&mut self, endpoint: Endpoint, call: &mut Call<'_>) -> Result<Answer> {
        let key = endpoint.location();
        let Some(volume) = self.saves.mounted.get_mut(&key) else {
            return Ok(failure(MISSING));
        };
        let cmd = call.cmd;
        if matches!(endpoint, Root(_)) && cmd == 10 {
            let Some(store) = self.saves.store.as_mut() else {
                return Ok(failure(MISSING));
            };
            return Ok(answer(
                volume.commit(store.as_mut()).map(|()| Answer::default()),
            ));
        }
        let fs = &mut volume.fs;
        match endpoint {
            Root(_) => {
                let Ok(a) = path(call, 0)? else {
                    return Ok(failure(BAD));
                };
                let b = if matches!(cmd, 5 | 6) {
                    let Ok(b) = path(call, 1)? else {
                        return Ok(failure(BAD));
                    };
                    b
                } else {
                    String::new()
                };
                let mode = if matches!(cmd, 0 | 8 | 9) {
                    call.scalar()?
                } else {
                    0
                };
                let result = match cmd {
                    0 => {
                        let args = call.fixed::<16>()?;
                        let size =
                            i64::from_le_bytes(args[8..].try_into().map_err(|_| Error::Ipc)?);
                        fs.create_file(&a, size, mode)
                    }
                    1 => fs.delete_file(&a),
                    2 => fs.create_directory(&a),
                    3 => fs.delete_directory(&a),
                    4 => fs.delete_directory_recursively(&a),
                    5 => fs.rename_file(&a, &b),
                    6 => fs.rename_directory(&a, &b),
                    7 => {
                        return Ok(answer(fs.entry_type(&a).map(|kind| {
                            Answer::value(u32::from(kind == EntryType::File).to_le_bytes())
                        })));
                    }
                    8 => {
                        let access = match mode {
                            1 => FileMode::Read,
                            2 => FileMode::Write,
                            3 => FileMode::ReadWrite,
                            6 => FileMode::WriteAppend,
                            7 => FileMode::ReadWriteAppend,
                            _ => return Ok(failure(BAD)),
                        };
                        return Ok(answer(
                            fs.open_file(&a, access)
                                .map(|id| Answer::child(Service::Save(File(key, id)))),
                        ));
                    }
                    9 => {
                        let filter = match mode & 0x7fff_ffff {
                            1 => DirectoryFilter::Directories,
                            2 => DirectoryFilter::Files,
                            3 => DirectoryFilter::All,
                            _ => return Ok(failure(BAD)),
                        };
                        return Ok(answer(fs.open_directory(&a, filter).map(|id| {
                            Answer::child(Service::Save(Directory(key, id, mode >> 31 != 0)))
                        })));
                    }
                    11 | 12 => {
                        let value = if cmd == 11 {
                            fs.free_space(&a)
                        } else {
                            fs.total_space(&a)
                        };
                        return Ok(answer(value.map(|v| Answer::value(v.to_le_bytes()))));
                    }
                    13 => fs.clean_directory_recursively(&a),
                    _ => return Err(Error::Service("save directory", cmd)),
                };
                Ok(answer(result.map(|()| Answer::default())))
            }
            File(_, id) => {
                let result = match cmd {
                    0 | 1 => {
                        let data = call.fixed::<24>()?;
                        let option = call.scalar()?;
                        let offset =
                            i64::from_le_bytes(data[8..16].try_into().map_err(|_| Error::Ipc)?);
                        let size =
                            i64::from_le_bytes(data[16..].try_into().map_err(|_| Error::Ipc)?);
                        if !(0..=fs::MAX_IO as i64).contains(&size) || offset < 0 {
                            return Ok(failure(BAD));
                        }
                        let n = size as usize;
                        if cmd == 0 {
                            if call.capacity(0, n)? < n {
                                return Ok(failure(BAD));
                            }
                            let data = match fs.read(id, offset, size, option) {
                                Ok(data) => data,
                                Err(e) => return Ok(answer(Err(e))),
                            };
                            call.put(0, &data)?;
                            return Ok(Answer::value((data.len() as u64).to_le_bytes()));
                        }
                        // Flush only reaches the guest filesystem. Publishing a
                        // transaction to its backing store requires FS Commit.
                        if option > 1 {
                            return Ok(failure(BAD));
                        }
                        let Some((address, count)) = call.req.descriptors.input_buffer(0) else {
                            return Ok(failure(BAD));
                        };
                        if count < size as u64 {
                            return Ok(failure(BAD));
                        }
                        let mut data = vec![0; n];
                        if n > 0 {
                            call.memory.read(address, &mut data)?;
                        }
                        fs.write(id, offset, &data, 0)
                            .and_then(|()| if option == 1 { fs.flush(id) } else { Ok(()) })
                    }
                    2 => fs.flush(id),
                    3 => fs.set_size(id, i64::from_le_bytes(call.fixed()?)),
                    4 => {
                        return Ok(answer(
                            fs.get_size(id).map(|n| Answer::value(n.to_le_bytes())),
                        ));
                    }
                    _ => return Err(Error::Service("save file", cmd)),
                };
                Ok(answer(result.map(|()| Answer::default())))
            }
            Directory(_, id, no_size) => {
                if cmd == 1 {
                    return Ok(answer(
                        fs.entry_count(id).map(|n| Answer::value(n.to_le_bytes())),
                    ));
                }
                if cmd != 0 {
                    return Err(Error::Service("save listing", cmd));
                }
                let cap = call.capacity(0, fs::MAX_IO)? / ENTRY;
                let entries = match fs.read_directory(id, cap as i64) {
                    Ok(entries) => entries,
                    Err(e) => return Ok(answer(Err(e))),
                };
                let mut data = vec![0; entries.len() * ENTRY];
                for (entry, row) in entries.iter().zip(data.as_chunks_mut::<ENTRY>().0) {
                    row[..entry.name.len()].copy_from_slice(entry.name.as_bytes());
                    row[0x301] = u8::from(entry.is_directory);
                    row[0x304] = u8::from(!entry.is_directory);
                    if !no_size {
                        row[0x308..].copy_from_slice(&entry.size.to_le_bytes());
                    }
                }
                call.put(0, &data)?;
                Ok(Answer::value((entries.len() as u64).to_le_bytes()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{PAGE, State};
    use fs::snapshot::{Fingerprint, fingerprint};
    use ryubing_ipc::{BufferDescriptor, Command, Response, StaticDescriptor};

    #[derive(Default)]
    struct Samples(BTreeMap<Location, Vec<u8>>);
    impl Store for Samples {
        fn read(&self, key: Location) -> std::io::Result<Option<Vec<u8>>> {
            Ok(self.0.get(&key).cloned())
        }
        fn replace(
            &mut self,
            key: Location,
            expected: Option<Fingerprint>,
            bytes: &[u8],
        ) -> std::io::Result<()> {
            assert_eq!(self.0.get(&key).map(|b| fingerprint(b)), expected);
            self.0.insert(key, bytes.to_vec());
            Ok(())
        }
    }
    const ID: u64 = 0x12345000;
    fn attributes() -> [u8; 72] {
        let mut data = [0; 72];
        data[0] = 1;
        data[8..16].copy_from_slice(&ID.to_le_bytes());
        data[16..32].copy_from_slice(&user::DEFAULT_USER_ID);
        data[40] = 1;
        data
    }
    #[test]
    fn save_identity_rejects_other_accounts_titles_and_system_data() {
        let a = attributes();
        assert!(location(&a, ID, user::DEFAULT_USER_ID).is_some());
        for index in [0, 8, 16, 32, 40, 41, 42, 44, 71] {
            let mut b = a;
            b[index] ^= 0x80;
            assert!(location(&b, ID, user::DEFAULT_USER_ID).is_none(), "{index}");
        }
        let mut b = a;
        b[8..16].fill(0);
        b[40] = 3;
        assert!(location(&b, ID, user::DEFAULT_USER_ID).is_none());
        b[16..32].fill(0);
        assert_eq!(
            location(&b, ID, user::DEFAULT_USER_ID),
            Some(Location::device(ID).unwrap())
        );
    }
    fn cmd(n: u32, data: impl Into<Vec<u8>>) -> Command {
        Command {
            command_id: n,
            data: data.into(),
            ..Default::default()
        }
    }
    fn path_cmd(n: u32, data: impl Into<Vec<u8>>) -> Command {
        let mut command = cmd(n, data);
        command.descriptors.statics.push(StaticDescriptor {
            index: 0,
            address: PAGE,
            size: fs::PATH_BYTES as u64,
        });
        command
    }
    fn io(write: bool, n: u64, cap: u64) -> Command {
        let mut request = cmd(
            u32::from(write),
            [0u64.to_le_bytes(), 0u64.to_le_bytes(), n.to_le_bytes()].concat(),
        );
        let descriptor = BufferDescriptor {
            address: PAGE * 2,
            size: cap,
            ..Default::default()
        };
        if write {
            request.descriptors.send.push(descriptor);
        } else {
            request.descriptors.receive.push(descriptor);
        }
        request
    }

    struct Guest {
        services: Services,
        memory: AddressSpace,
        objects: Handles<Object>,
        fsp: u32,
    }
    impl Guest {
        fn open() -> Self {
            let mut services = Services::new();
            services.applet.program_id = Some(ID);
            services.saves.store = Some(Box::<Samples>::default());
            let mut memory = AddressSpace::new();
            memory
                .map(PAGE, 3 * PAGE, State::Heap, Permissions::ReadWrite)
                .unwrap();
            let mut objects = Handles::new(16).unwrap();
            let fsp = objects
                .insert(Object::Channel(Service::FileSystem))
                .unwrap();
            let mut g = Self {
                services,
                objects,
                memory,
                fsp,
            };
            assert_eq!(g.call(fsp, cmd(51, attributes()), 0).result, BAD);
            let mut init = cmd(1, [0; 8]);
            init.descriptors.handles = Some(Wire {
                pid: Some(0),
                ..Default::default()
            });
            assert_eq!(g.call(fsp, init, 0).result, 0);
            g
        }
        fn call(&mut self, h: u32, c: Command, n: usize) -> Response {
            let mut input = [0; 256];
            c.write(&mut input, 0).unwrap();
            let raw = self
                .services
                .route(&mut self.objects, &mut self.memory, h, 0, &input, 0)
                .unwrap();
            Response::decode(&raw, 0, false, n).unwrap()
        }
        fn child(&mut self, h: u32, c: Command) -> u32 {
            let reply = self.call(h, c, 0);
            assert_eq!(reply.result, 0);
            reply.handles().unwrap().moved[0]
        }
        fn mount(&mut self) -> u32 {
            self.child(self.fsp, cmd(51, attributes()))
        }
        fn path(&mut self, s: &[u8]) {
            let mut data = [0; fs::PATH_BYTES];
            data[..s.len()].copy_from_slice(s);
            self.memory.write(PAGE, &data).unwrap();
        }
        fn close(&mut self, h: u32) {
            assert!(self.services.close(&mut self.objects, h));
        }
    }
    #[test]
    fn write_commit_reopen_and_directory_listing_cross_the_ipc_boundary() {
        let mut g = Guest::open();
        let root = g.mount();
        g.path(b"/score");
        assert_eq!(
            g.call(
                root,
                path_cmd(0, [0u64.to_le_bytes(), 4u64.to_le_bytes()].concat()),
                0
            )
            .result,
            0
        );
        let file = g.child(root, path_cmd(8, 3u32.to_le_bytes()));
        g.memory.write(2 * PAGE, b"good!").unwrap();
        assert_eq!(g.call(file, io(true, 5, 4), 0).result, BAD);
        assert_eq!(g.call(file, io(true, 4, 5), 0).result, 0);
        g.close(file);
        assert_eq!(g.call(root, cmd(10, []), 0).result, 0);
        g.close(root);
        assert!(g.services.saves.mounted.is_empty());
        let root = g.mount();
        let file = g.child(root, path_cmd(8, 1u32.to_le_bytes()));
        g.memory.write(2 * PAGE, &[0x7b; 8]).unwrap();
        assert_eq!(g.call(file, io(false, 8, 8), 8).data, 4u64.to_le_bytes());
        assert_eq!(g.memory.bytes::<8>(2 * PAGE).unwrap(), *b"good{{{{");
        g.close(file);
        g.path(b"/");
        let dir = g.child(root, path_cmd(9, 3u32.to_le_bytes()));
        assert_eq!(g.call(dir, cmd(1, []), 8).data, 1u64.to_le_bytes());
        let mut list = cmd(0, []);
        list.descriptors.receive.push(BufferDescriptor {
            address: PAGE * 2,
            size: ENTRY as u64,
            ..Default::default()
        });
        assert_eq!(g.call(dir, list.clone(), 8).data, 1u64.to_le_bytes());
        assert_eq!(g.memory.bytes::<6>(2 * PAGE).unwrap(), *b"score\0");
        assert_eq!(g.memory.bytes::<1>(2 * PAGE + 0x304).unwrap(), [1]);
        assert_eq!(
            g.memory.bytes::<8>(2 * PAGE + 0x308).unwrap(),
            4u64.to_le_bytes()
        );
        assert_eq!(g.call(dir, list, 8).data, [0; 8]);
        g.close(dir);
        g.close(root);
    }
    #[test]
    fn uncommitted_data_and_invalid_inputs_cannot_escape_a_mount() {
        let mut g = Guest::open();
        let root = g.mount();
        for bad in [b"/../x".as_slice(), b"/a//b", b"/a\0extra", b"/a\\b"] {
            g.path(bad);
            assert_eq!(g.call(root, path_cmd(2, []), 0).result, BAD);
        }
        g.path(b"/a");
        let mut c = path_cmd(2, []);
        c.descriptors.statics[0].size = 4;
        let mut buf = [0; 256];
        c.write(&mut buf, 0).unwrap();
        assert!(
            g.services
                .route(&mut g.objects, &mut g.memory, root, 0, &buf, 0)
                .is_err()
        );
        assert_eq!(g.call(root, path_cmd(2, []), 0).result, 0);
        g.close(root);
        let root = g.mount();
        assert_eq!(g.call(root, path_cmd(3, []), 0).result, MISSING);
    }
}
