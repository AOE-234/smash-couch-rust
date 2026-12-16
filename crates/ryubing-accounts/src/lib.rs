#![forbid(unsafe_code)]

//! Read-only account, profile and settings services for one offline process.
//! All request and response data uses the guest's little-endian wire format.
//! The parent owns IPC framing, descriptors, object handles and guest memory.

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Service {
    Account,
    Profile,
    Settings,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Reply {
    pub code: u32,
    pub data: Vec<u8>,
    pub buffer: Vec<u8>,
    pub child: Option<Service>,
}

pub const SUCCESS: u32 = 0;

// Parent-only outcomes. These are not Horizon result codes.
// The parent must translate them before constructing a guest response.
pub const UNSUPPORTED: u32 = u32::MAX;
pub const MALFORMED_REQUEST: u32 = u32::MAX - 1;
pub const STORAGE_UNAVAILABLE: u32 = u32::MAX - 2;

// Account/ResultCode.cs
pub const NULL_ARGUMENT: u32 = (20 << 9) | 124;
pub const INVALID_ARGUMENT: u32 = (22 << 9) | 124;
pub const INVALID_BUFFER_SIZE: u32 = (31 << 9) | 124;
pub const INVALID_BUFFER: u32 = (32 << 9) | 124;
pub const INTERNET_REQUEST_DENIED: u32 = (59 << 9) | 124;
pub const USER_NOT_FOUND: u32 = (100 << 9) | 124;

// Settings/ResultCode.cs
pub const NULL_LANGUAGE_CODE_BUFFER: u32 = (621 << 9) | 105;
pub const LANGUAGE_OUT_OF_RANGE: u32 = (625 << 9) | 105;
pub const NULL_DEVICE_NICKNAME_BUFFER: u32 = (808 << 9) | 105;

pub const USER_ID_SIZE: usize = 0x10;
pub const PROFILE_BASE_SIZE: usize = 0x38;
pub const USER_DATA_SIZE: usize = 0x80;
pub const NICKNAME_SIZE: usize = 0x20;
pub const DEVICE_NICKNAME_SIZE: usize = 0x80;
pub const LANGUAGE_CODE_SIZE: usize = 8;

// Local resource limits, independent of guest-provided sizes.
pub const MAX_IMAGE_BYTES: usize = 1024 * 1024;
pub const MAX_USER_LIST_BYTES: usize = 0xffff;

const MAX_ALLOCATION: usize = MAX_IMAGE_BYTES;
const LEGACY_LANGUAGE_COUNT: usize = 15;

// UserId("00000000000000010000000000000000").
// High is written first as an LE i64, followed by Low as an LE i64.
pub const DEFAULT_USER_ID: [u8; USER_ID_SIZE] = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

pub const DEFAULT_NICKNAME: &str = "RyuPlayer";
pub const DEVICE_NICKNAME: &[u8] = b"Ryujinx's Switch\0";

pub const REGION_USA: u32 = 1;
pub const AMERICAN_ENGLISH: usize = 1;

/// Indexed by SystemLanguage, in the original SystemStateMgr order.
/// Each entry is the complete eight-byte LanguageCode wire representation.
pub const LANGUAGE_CODES: [[u8; LANGUAGE_CODE_SIZE]; 18] = [
    *b"ja\0\0\0\0\0\0", // Japanese
    *b"en-US\0\0\0",    // AmericanEnglish
    *b"fr\0\0\0\0\0\0", // French
    *b"de\0\0\0\0\0\0", // German
    *b"it\0\0\0\0\0\0", // Italian
    *b"es\0\0\0\0\0\0", // Spanish
    *b"zh-CN\0\0\0",    // Chinese
    *b"ko\0\0\0\0\0\0", // Korean
    *b"nl\0\0\0\0\0\0", // Dutch
    *b"pt\0\0\0\0\0\0", // Portuguese
    *b"ru\0\0\0\0\0\0", // Russian
    *b"zh-TW\0\0\0",    // Taiwanese
    *b"en-GB\0\0\0",    // BritishEnglish
    *b"fr-CA\0\0\0",    // CanadianFrench
    *b"es-419\0\0",     // LatinAmericanSpanish
    *b"zh-Hans\0",      // SimplifiedChinese
    *b"zh-Hant\0",      // TraditionalChinese
    *b"pt-BR\0\0\0",    // BrazilianPortuguese
];

pub const DEFAULT_LANGUAGE_CODE: [u8; LANGUAGE_CODE_SIZE] = LANGUAGE_CODES[AMERICAN_ENGLISH];

/// Optional caller-supplied local profile fields.
///
/// The caller supplies trusted configuration, outside the guest command path.
/// An absent timestamp is represented by zero without consulting a host clock.
/// Image bytes are opaque and are copied into bounded, owned storage.
#[derive(Default)]
pub struct ProfileData<'a> {
    pub user_id: Option<[u8; USER_ID_SIZE]>,
    pub nickname: Option<&'a str>,
    pub last_modified_timestamp: Option<i64>,
    pub user_data: Option<[u8; USER_DATA_SIZE]>,
    pub image: Option<&'a [u8]>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ProfileError {
    NullUserId,
    InvalidNickname,
    InvalidImageSize,
    StorageUnavailable,
}

pub struct State {
    user_id: [u8; USER_ID_SIZE],
    nickname: [u8; NICKNAME_SIZE],
    last_modified_timestamp: i64,
    user_data: [u8; USER_DATA_SIZE],
    image: Option<Vec<u8>>,
    user_account_switch_lock: Option<bool>,
}

impl Default for State {
    fn default() -> Self {
        let mut nickname = [0; NICKNAME_SIZE];
        let name = DEFAULT_NICKNAME.as_bytes();
        nickname[..name.len()].copy_from_slice(name);

        // ProfileServer.Get clears the full structure before writing these
        // fields. The unknown u32 at offset zero remains zero.
        let mut user_data = [0; USER_DATA_SIZE];
        user_data[4..8].copy_from_slice(&1u32.to_le_bytes());
        user_data[8] = 1;

        Self {
            user_id: DEFAULT_USER_ID,
            nickname,
            last_modified_timestamp: 0,
            user_data,
            image: None,
            user_account_switch_lock: None,
        }
    }
}

type ServiceResult = Result<Reply, u32>;

/// Reserve before writing so allocation failure remains recoverable.
/// Every vector populated by this module passes through this function.
fn reserve_bytes(size: usize) -> Result<Vec<u8>, u32> {
    if size > MAX_ALLOCATION {
        return Err(STORAGE_UNAVAILABLE);
    }

    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| STORAGE_UNAVAILABLE)?;
    Ok(bytes)
}

fn copy_bytes(source: &[u8]) -> Result<Vec<u8>, u32> {
    let mut bytes = reserve_bytes(source.len())?;
    bytes.extend_from_slice(source);
    Ok(bytes)
}

impl Reply {
    fn empty(code: u32) -> Self {
        Self {
            code,
            data: Vec::new(),
            buffer: Vec::new(),
            child: None,
        }
    }

    fn inline(data: &[u8]) -> ServiceResult {
        Ok(Self {
            data: copy_bytes(data)?,
            ..Self::empty(SUCCESS)
        })
    }

    fn output(data: &[u8], buffer: &[u8]) -> ServiceResult {
        Ok(Self {
            data: copy_bytes(data)?,
            buffer: copy_bytes(buffer)?,
            ..Self::empty(SUCCESS)
        })
    }

    fn profile_child() -> Self {
        Self {
            child: Some(Service::Profile),
            ..Self::empty(SUCCESS)
        }
    }
}

/// Exact packed request payload size, excluding CMIF headers, transport
/// padding, PID descriptors, buffer descriptors and object identifiers.
///
/// None means the command has no implementation in this offline service.
pub fn inline_size(service: Service, cmd: u32) -> Option<usize> {
    match service {
        Service::Account => match cmd {
            0 | 2 | 3 | 4 | 50 | 60 | 131 | 141 | 150 => Some(0),
            1 | 5 => Some(USER_ID_SIZE),
            51 => Some(1),
            // InitializeApplicationInfo includes the u64 PID field even
            // though the original implementation skips reading it.
            100 | 140 | 160 => Some(8),
            _ => None,
        },
        Service::Profile => match cmd {
            0 | 1 | 10 | 11 => Some(0),
            _ => None,
        },
        Service::Settings => match cmd {
            0 | 1 | 3 | 4 | 5 | 6 | 8 | 11 => Some(0),
            2 => Some(4),
            _ => None,
        },
    }
}

impl State {
    /// Construct one open local user without persistent or host resources.
    pub fn with_profile(profile: ProfileData<'_>) -> Result<Self, ProfileError> {
        let mut state = Self::default();

        if let Some(id) = profile.user_id {
            if id == [0; USER_ID_SIZE] {
                return Err(ProfileError::NullUserId);
            }
            state.user_id = id;
        }

        if let Some(name) = profile.nickname {
            let bytes = name.as_bytes();

            if bytes.is_empty() || bytes.len() > NICKNAME_SIZE || bytes.contains(&0) {
                return Err(ProfileError::InvalidNickname);
            }

            state.nickname = [0; NICKNAME_SIZE];
            state.nickname[..bytes.len()].copy_from_slice(bytes);
        }

        if let Some(timestamp) = profile.last_modified_timestamp {
            state.last_modified_timestamp = timestamp;
        }

        if let Some(user_data) = profile.user_data {
            state.user_data = user_data;
        }

        if let Some(image) = profile.image {
            if image.is_empty() || image.len() > MAX_IMAGE_BYTES {
                return Err(ProfileError::InvalidImageSize);
            }

            state.image = Some(copy_bytes(image).map_err(|_| ProfileError::StorageUnavailable)?);
        }

        Ok(state)
    }

    /// Supply the active application's UserAccountSwitchLock property.
    /// This is process configuration and is never set by a guest command.
    pub fn with_user_account_switch_lock(mut self, locked: bool) -> Self {
        self.user_account_switch_lock = Some(locked);
        self
    }

    pub fn user_id(&self) -> [u8; 16] {
        self.user_id
    }

    /// Dispatch one request with an exact packed payload.
    ///
    /// The parent must validate descriptor presence, type, address range
    /// and access before passing the output capacity in bytes.
    /// A zero capacity can represent a present, zero-length list.
    ///
    /// Only the returned buffer bytes are to be copied to the guest.
    /// Errors never carry output data, buffer writes or child objects.
    pub fn dispatch(&mut self, service: Service, cmd: u32, data: &[u8], capacity: usize) -> Reply {
        let Some(expected) = inline_size(service, cmd) else {
            return Reply::empty(UNSUPPORTED);
        };

        if data.len() != expected {
            let code = match service {
                Service::Account | Service::Profile => INVALID_ARGUMENT,
                Service::Settings => MALFORMED_REQUEST,
            };
            return Reply::empty(code);
        }

        let result = match service {
            Service::Account => self.account(cmd, data, capacity),
            Service::Profile => self.profile(cmd, capacity),
            Service::Settings => self.settings(cmd, data, capacity),
        };

        result.unwrap_or_else(Reply::empty)
    }

    fn account(&self, cmd: u32, data: &[u8], capacity: usize) -> ServiceResult {
        match cmd {
            // GetUserCount
            0 => Reply::inline(&1i32.to_le_bytes()),

            // GetUserExistence and GetProfile
            1 | 5 => {
                let id: [u8; USER_ID_SIZE] = data.try_into().map_err(|_| INVALID_ARGUMENT)?;

                if id == [0; USER_ID_SIZE] {
                    return Err(NULL_ARGUMENT);
                }

                let exists = id == self.user_id;

                if cmd == 1 {
                    Reply::inline(&[u8::from(exists)])
                } else if exists {
                    Ok(Reply::profile_child())
                } else {
                    Err(USER_NOT_FOUND)
                }
            }

            // ListAllUsers, ListOpenUsers and ListQualifiedUsers.
            // The sole local user starts open.
            2 | 3 | 141 => self.user_list(capacity, true),

            // GetLastOpenedUser
            4 => Reply::inline(&self.user_id),

            // IsUserRegistrationRequestPermitted for acc:u0.
            // The PID is supplied by the transport.
            50 => Reply::inline(&[0]),

            // TrySelectUserWithoutInteraction
            51 => match data {
                [0] => Reply::inline(&self.user_id),
                // Offline operation cannot satisfy an online requirement.
                [1] => Err(INTERNET_REQUEST_DENIED),
                _ => Err(INVALID_ARGUMENT),
            },

            // ListOpenContextStoredUsers.
            // AccountManager initializes the stored snapshot as empty.
            60 | 131 => self.user_list(capacity, false),

            // InitializeApplicationInfo and its versioned aliases.
            // The source returns success without retaining application
            // information. The packed u64 is still required.
            100 | 140 | 160 => {
                let _pid_placeholder =
                    u64::from_le_bytes(data.try_into().map_err(|_| INVALID_ARGUMENT)?);
                Ok(Reply::empty(SUCCESS))
            }

            // IsUserAccountSwitchLocked
            150 => {
                let locked = self.user_account_switch_lock.ok_or(UNSUPPORTED)?;
                Reply::inline(&[u8::from(locked)])
            }

            _ => Err(UNSUPPORTED),
        }
    }

    fn user_list(&self, capacity: usize, include_user: bool) -> ServiceResult {
        if capacity > MAX_USER_LIST_BYTES {
            return Err(INVALID_BUFFER_SIZE);
        }

        // WriteUserList clears the entire destination, including a short
        // final entry and the unused space following the available users.
        let mut buffer = reserve_bytes(capacity)?;
        buffer.resize(capacity, 0);

        if include_user && capacity >= USER_ID_SIZE {
            buffer[..USER_ID_SIZE].copy_from_slice(&self.user_id);
        }

        Ok(Reply {
            buffer,
            ..Reply::empty(SUCCESS)
        })
    }

    fn profile_base(&self) -> [u8; PROFILE_BASE_SIZE] {
        let mut base = [0; PROFILE_BASE_SIZE];

        // ProfileBase is packed as UID, signed i64 timestamp and UTF-8 name.
        base[0x00..0x10].copy_from_slice(&self.user_id);
        base[0x10..0x18].copy_from_slice(&self.last_modified_timestamp.to_le_bytes());
        base[0x18..0x38].copy_from_slice(&self.nickname);

        base
    }

    fn profile(&self, cmd: u32, capacity: usize) -> ServiceResult {
        match cmd {
            // Get
            0 => {
                if capacity < USER_DATA_SIZE {
                    return Err(INVALID_BUFFER_SIZE);
                }

                Reply::output(&self.profile_base(), &self.user_data)
            }

            // GetBase
            1 => Reply::inline(&self.profile_base()),

            // GetImageSize and LoadImage
            10 | 11 => {
                let image = self.image.as_deref().ok_or(UNSUPPORTED)?;
                let length = u32::try_from(image.len()).map_err(|_| INVALID_BUFFER_SIZE)?;
                let length_bytes = length.to_le_bytes();

                if cmd == 10 {
                    return Reply::inline(&length_bytes);
                }

                if image.len() > capacity {
                    return Err(INVALID_BUFFER_SIZE);
                }

                Reply::output(&length_bytes, image)
            }

            _ => Err(UNSUPPORTED),
        }
    }

    fn settings(&self, cmd: u32, data: &[u8], capacity: usize) -> ServiceResult {
        match cmd {
            // GetLanguageCode
            0 => Reply::inline(&DEFAULT_LANGUAGE_CODE),

            // GetAvailableLanguageCodes
            1 => Self::language_list(capacity, LEGACY_LANGUAGE_COUNT),

            // MakeLanguageCode
            2 => {
                let raw: [u8; 4] = data.try_into().map_err(|_| MALFORMED_REQUEST)?;
                let index =
                    usize::try_from(i32::from_le_bytes(raw)).map_err(|_| LANGUAGE_OUT_OF_RANGE)?;

                let code = LANGUAGE_CODES.get(index).ok_or(LANGUAGE_OUT_OF_RANGE)?;

                Reply::inline(code)
            }

            // GetAvailableLanguageCodeCount
            3 => {
                let count = LANGUAGE_CODES.len().min(LEGACY_LANGUAGE_COUNT);
                let count = u32::try_from(count).map_err(|_| STORAGE_UNAVAILABLE)?;
                Reply::inline(&count.to_le_bytes())
            }

            // GetRegionCode
            4 => Reply::inline(&REGION_USA.to_le_bytes()),

            // GetAvailableLanguageCodes2
            5 => Self::language_list(capacity, LANGUAGE_CODES.len()),

            // GetAvailableLanguageCodeCount2
            6 => {
                let count = u32::try_from(LANGUAGE_CODES.len()).map_err(|_| STORAGE_UNAVAILABLE)?;
                Reply::inline(&count.to_le_bytes())
            }

            // GetQuestFlag
            8 => Reply::inline(&[0]),

            // GetDeviceNickName
            11 => {
                if capacity == 0 {
                    return Err(NULL_DEVICE_NICKNAME_BUFFER);
                }

                // The source warns on a descriptor size other than 0x80
                // and writes only the ASCII name and its terminating NUL.
                if capacity < DEVICE_NICKNAME.len() {
                    return Err(MALFORMED_REQUEST);
                }

                Reply::output(&[], DEVICE_NICKNAME)
            }

            _ => Err(UNSUPPORTED),
        }
    }

    fn language_list(capacity: usize, limit: usize) -> ServiceResult {
        // Clamp the entry count before computing or allocating output.
        // No partial entry or unused destination tail is written.
        let count = (capacity / LANGUAGE_CODE_SIZE)
            .min(limit)
            .min(LANGUAGE_CODES.len());

        let entries = LANGUAGE_CODES.get(..count).ok_or(MALFORMED_REQUEST)?;

        let count = u32::try_from(count).map_err(|_| STORAGE_UNAVAILABLE)?;

        Reply::output(&count.to_le_bytes(), entries.as_flattened())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Service::{Account, Profile, Settings};

    fn assert_error(reply: Reply, code: u32) {
        assert_eq!(reply.code, code);
        assert!(reply.data.is_empty());
        assert!(reply.buffer.is_empty());
        assert_eq!(reply.child, None);
    }

    #[test]
    fn packed_request_sizes_include_skipped_fields() {
        assert_eq!(inline_size(Account, 1), Some(16));
        assert_eq!(inline_size(Account, 5), Some(16));
        assert_eq!(inline_size(Account, 50), Some(0));
        assert_eq!(inline_size(Account, 51), Some(1));
        assert_eq!(inline_size(Settings, 2), Some(4));
        assert_eq!(inline_size(Profile, 0), Some(0));

        let mut state = State::default();

        for cmd in [100, 140, 160] {
            assert_eq!(inline_size(Account, cmd), Some(8));

            assert_error(state.dispatch(Account, cmd, &[0; 7], 0), 0x2c7c);
            assert_error(state.dispatch(Account, cmd, &[0; 9], 0), 0x2c7c);

            let reply = state.dispatch(Account, cmd, &[0xff; 8], 0);
            assert_eq!(reply, Reply::empty(0));
        }
    }

    #[test]
    fn default_uid_and_account_queries() {
        let mut state = State::default();
        let mut expected = [0u8; 16];
        expected[0] = 1;

        assert_eq!(state.user_id(), expected);
        assert_eq!(state.dispatch(Account, 0, &[], 0).data, [1, 0, 0, 0]);
        assert_eq!(state.dispatch(Account, 4, &[], 0).data, expected);
        assert_eq!(state.dispatch(Account, 1, &expected, 0).data, [1]);
        assert_eq!(state.dispatch(Account, 50, &[], 0).data, [0]);
        assert_eq!(state.dispatch(Account, 51, &[0], 0).data, expected);

        let reply = state.dispatch(Account, 5, &expected, 0);
        assert_eq!(reply.code, 0);
        assert_eq!(reply.child, Some(Profile));
        assert!(reply.data.is_empty());
        assert!(reply.buffer.is_empty());

        let mut other = [0u8; 16];
        other[8] = 1;

        assert_eq!(state.dispatch(Account, 1, &other, 0).data, [0]);
        assert_error(state.dispatch(Account, 5, &other, 0), 0xc87c);

        for cmd in [1, 5] {
            assert_error(state.dispatch(Account, cmd, &[0; 16], 0), 0x287c);
            assert_error(state.dispatch(Account, cmd, &[1; 15], 0), 0x2c7c);
            assert_error(state.dispatch(Account, cmd, &[1; 17], 0), 0x2c7c);
        }
    }

    #[test]
    fn user_lists_clear_tails_and_never_split_uids() {
        let mut state = State::default();
        let uid = state.user_id();

        for cmd in [2, 3, 141] {
            let empty = state.dispatch(Account, cmd, &[], 0);
            assert_eq!(empty, Reply::empty(0));

            let short = state.dispatch(Account, cmd, &[], 15);
            assert_eq!(short.code, 0);
            assert_eq!(short.buffer, [0; 15]);

            let exact = state.dispatch(Account, cmd, &[], 16);
            assert_eq!(exact.buffer, uid);
            assert!(exact.data.is_empty());

            let extra = state.dispatch(Account, cmd, &[], 35);
            assert_eq!(extra.buffer.len(), 35);
            assert_eq!(&extra.buffer[..16], &uid);
            assert_eq!(&extra.buffer[16..], &[0; 19]);
        }

        for cmd in [60, 131] {
            let stored = state.dispatch(Account, cmd, &[], 32);
            assert_eq!(stored.code, 0);
            assert_eq!(stored.buffer, [0; 32]);
        }

        assert_error(state.dispatch(Account, 2, &[], usize::MAX), 0x3e7c);
    }

    #[test]
    fn offline_selection_and_application_metadata() {
        let mut state = State::default();

        assert_error(state.dispatch(Account, 51, &[1], 0), 0x767c);
        assert_error(state.dispatch(Account, 51, &[2], 0), 0x2c7c);
        assert_error(state.dispatch(Account, 51, &[], 0), 0x2c7c);
        assert_error(state.dispatch(Account, 51, &[0, 0], 0), 0x2c7c);
        assert_error(state.dispatch(Account, 150, &[], 0), UNSUPPORTED);

        for locked in [false, true] {
            let mut configured = State::default().with_user_account_switch_lock(locked);

            assert_eq!(
                configured.dispatch(Account, 150, &[], 0).data,
                [u8::from(locked)]
            );
        }
    }

    #[test]
    fn default_profile_has_exact_base_and_user_data() {
        let mut state = State::default();

        let base = state.dispatch(Profile, 1, &[], 0);
        assert_eq!(base.code, 0);
        assert_eq!(base.data.len(), 56);
        assert!(base.buffer.is_empty());

        let mut expected_base = [0u8; 56];
        expected_base[0] = 1;
        expected_base[24..33].copy_from_slice(b"RyuPlayer");
        assert_eq!(base.data, expected_base);

        let full = state.dispatch(Profile, 0, &[], 128);
        assert_eq!(full.code, 0);
        assert_eq!(full.data, expected_base);

        let mut expected_user_data = [0u8; 128];
        expected_user_data[4] = 1;
        expected_user_data[8] = 1;
        assert_eq!(full.buffer, expected_user_data);

        assert_eq!(state.dispatch(Profile, 0, &[], 256).buffer.len(), 128);

        assert_error(state.dispatch(Profile, 0, &[], 127), 0x3e7c);
        assert_error(state.dispatch(Profile, 1, &[0], 0), 0x2c7c);
        assert_error(state.dispatch(Profile, 10, &[], 0), UNSUPPORTED);
        assert_error(state.dispatch(Profile, 11, &[], 128), UNSUPPORTED);
    }

    #[test]
    fn injected_profile_preserves_wire_bytes_and_image_length() {
        let mut uid = [0u8; 16];
        uid[2] = 0x44;
        uid[15] = 0x99;

        let mut user_data = [0u8; 128];
        user_data[127] = 0x7e;

        // Synthetic opaque bytes exercise the copy without an image asset.
        let mut synthetic = [0x31, 0x42, 0x53];

        let mut state = State::with_profile(ProfileData {
            user_id: Some(uid),
            nickname: Some("Guest"),
            last_modified_timestamp: Some(0x0102_0304_0506_0708),
            user_data: Some(user_data),
            image: Some(&synthetic),
        })
        .expect("valid synthetic profile");

        synthetic.fill(0);

        assert_eq!(state.user_id(), uid);
        assert_eq!(state.dispatch(Account, 4, &[], 0).data, uid);
        assert_eq!(state.dispatch(Account, 2, &[], 16).buffer, uid);

        let full = state.dispatch(Profile, 0, &[], 128);
        assert_eq!(&full.data[..16], &uid);
        assert_eq!(&full.data[16..24], &[8, 7, 6, 5, 4, 3, 2, 1]);
        assert_eq!(&full.data[24..29], b"Guest");
        assert_eq!(&full.data[29..], &[0; 27]);
        assert_eq!(full.buffer, user_data);

        let size = state.dispatch(Profile, 10, &[], 0);
        assert_eq!(size.data, [3, 0, 0, 0]);

        assert_error(state.dispatch(Profile, 11, &[], 2), 0x3e7c);

        let image = state.dispatch(Profile, 11, &[], 3);
        assert_eq!(image.data, [3, 0, 0, 0]);
        assert_eq!(image.buffer, [0x31, 0x42, 0x53]);
    }

    #[test]
    fn invalid_profile_configuration_is_rejected() {
        assert!(matches!(
            State::with_profile(ProfileData {
                user_id: Some([0; 16]),
                ..ProfileData::default()
            }),
            Err(ProfileError::NullUserId)
        ));

        for name in ["", "A\0B", "123456789012345678901234567890123"] {
            assert!(matches!(
                State::with_profile(ProfileData {
                    nickname: Some(name),
                    ..ProfileData::default()
                }),
                Err(ProfileError::InvalidNickname)
            ));
        }

        assert!(matches!(
            State::with_profile(ProfileData {
                image: Some(&[]),
                ..ProfileData::default()
            }),
            Err(ProfileError::InvalidImageSize)
        ));

        assert_eq!(reserve_bytes(usize::MAX), Err(STORAGE_UNAVAILABLE));
    }

    #[test]
    fn english_region_and_language_indices() {
        let mut state = State::default();

        let english = state.dispatch(Settings, 0, &[], 0);
        assert_eq!(english.data, [0x65, 0x6e, 0x2d, 0x55, 0x53, 0, 0, 0]);

        assert_eq!(state.dispatch(Settings, 4, &[], 0).data, [1, 0, 0, 0]);
        assert_eq!(state.dispatch(Settings, 8, &[], 0).data, [0]);

        for (index, expected) in [
            (0i32, *b"ja\0\0\0\0\0\0"),
            (1, *b"en-US\0\0\0"),
            (12, *b"en-GB\0\0\0"),
            (14, *b"es-419\0\0"),
            (15, *b"zh-Hans\0"),
            (16, *b"zh-Hant\0"),
            (17, *b"pt-BR\0\0\0"),
        ] {
            let reply = state.dispatch(Settings, 2, &index.to_le_bytes(), 0);
            assert_eq!(reply.code, 0);
            assert_eq!(reply.data, expected);
        }

        for index in [-1i32, 18, i32::MIN, i32::MAX] {
            assert_error(
                state.dispatch(Settings, 2, &index.to_le_bytes(), 0),
                0x4e269,
            );
        }

        assert_error(state.dispatch(Settings, 2, &[0; 3], 0), MALFORMED_REQUEST);
        assert_error(state.dispatch(Settings, 2, &[0; 5], 0), MALFORMED_REQUEST);
    }

    #[test]
    fn language_lists_use_complete_entries_and_version_limits() {
        let mut state = State::default();

        assert_eq!(state.dispatch(Settings, 3, &[], 0).data, [15, 0, 0, 0]);
        assert_eq!(state.dispatch(Settings, 6, &[], 0).data, [18, 0, 0, 0]);

        for cmd in [1, 5] {
            let short = state.dispatch(Settings, cmd, &[], 7);
            assert_eq!(short.data, [0, 0, 0, 0]);
            assert!(short.buffer.is_empty());

            let partial = state.dispatch(Settings, cmd, &[], 23);
            assert_eq!(partial.data, [2, 0, 0, 0]);
            assert_eq!(partial.buffer.len(), 16);
            assert_eq!(&partial.buffer[..8], b"ja\0\0\0\0\0\0");
            assert_eq!(&partial.buffer[8..], b"en-US\0\0\0");
        }

        let legacy = state.dispatch(Settings, 1, &[], 256);
        assert_eq!(legacy.data, [15, 0, 0, 0]);
        assert_eq!(legacy.buffer.len(), 120);
        assert_eq!(&legacy.buffer[112..], b"es-419\0\0");

        let current = state.dispatch(Settings, 5, &[], usize::MAX);
        assert_eq!(current.data, [18, 0, 0, 0]);
        assert_eq!(current.buffer.len(), 144);
        assert_eq!(&current.buffer[120..128], b"zh-Hans\0");
        assert_eq!(&current.buffer[128..136], b"zh-Hant\0");
        assert_eq!(&current.buffer[136..144], b"pt-BR\0\0\0");
    }

    #[test]
    fn device_nickname_and_unsupported_commands() {
        let mut state = State::default();

        let nickname = state.dispatch(Settings, 11, &[], 128);
        assert_eq!(nickname.code, 0);
        assert!(nickname.data.is_empty());
        assert_eq!(nickname.buffer.as_slice(), b"Ryujinx's Switch\0");

        assert_error(state.dispatch(Settings, 11, &[], 0), 0x65069);
        assert_error(state.dispatch(Settings, 11, &[], 16), MALFORMED_REQUEST);

        for (service, cmd) in [
            (Account, 101),
            (Account, 103),
            (Account, 110),
            (Account, 111),
            (Account, 130),
            (Profile, 2),
            (Settings, 7),
            (Settings, 9),
            (Settings, u32::MAX),
        ] {
            assert_eq!(inline_size(service, cmd), None);
            assert_error(state.dispatch(service, cmd, &[], 0), UNSUPPORTED);
        }
    }
}
