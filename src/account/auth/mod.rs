//! Persistent account authorization and stable installation identity.
//!
//! Both records are kept in the operating system credential service. There is
//! deliberately no plaintext fallback: credentials use Windows Credential Manager
//! through the `keyring` crate.

use std::fmt;

use anyhow::{Context, Result, bail};
use keyring::{Entry, Error as KeyringError};
mod generation;
mod secret;
pub(crate) use secret::SecretEntry;

pub(crate) fn enroll_resident() -> Result<()> {
    use crate::platform::host_service::vault;
    if vault::applies()? {
        return Ok(());
    }
    ensure_resident_owner()?;
    let identity = KeyringIdentityStore::new()?
        .load_existing()?
        .context("尚未建立本機身分")?;
    let session = KeyringSessionStore::new()?
        .load()?
        .context("請先登入帳號")?;
    SecretEntry::new(SERVICE, IDENTITY_ACCOUNT)?.enroll()?;
    SecretEntry::new(SERVICE, SESSION_ACCOUNT)?.enroll()?;
    SecretEntry::new(SERVICE, generation::ACCOUNT)?.enroll()?;
    crate::features::host::enroll_settings(
        session.user_id(),
        &identity.client_identity()?.device_id,
    )?;
    crate::features::host::transfer_guest_settings(&identity.client_identity()?.client_id, true)?;
    crate::features::host::displays::transfer_preferences(true)?;
    std::fs::write(vault::root()?.join("enabled"), b"OpenUUYC unattended v1\n")?;
    SecretEntry::new(SERVICE, SESSION_ACCOUNT)?.clear_portable()?;
    Ok(())
}
fn ensure_resident_owner() -> Result<()> {
    use crate::platform::host_service::vault;
    anyhow::ensure!(
        vault::owner()? == Some(vault::sid(std::process::id())?),
        "服務未登記到目前 Windows 使用者"
    );
    Ok(())
}
pub(crate) fn restore_portable() -> Result<()> {
    use crate::platform::host_service::vault;
    if !vault::applies()? {
        return Ok(());
    }
    ensure_resident_owner()?;
    let identity = KeyringIdentityStore::new()?.load_existing()?;
    let session = KeyringSessionStore::new()?.load()?;
    if let Some(identity) = &identity {
        crate::features::host::transfer_guest_settings(
            &identity.client_identity()?.client_id,
            false,
        )?;
    }
    if let (Some(identity), Some(session)) = (identity, session) {
        crate::features::host::restore_portable_settings(
            session.user_id(),
            &identity.client_identity()?.device_id,
        )?;
    }
    SecretEntry::new(SERVICE, IDENTITY_ACCOUNT)?.restore_portable()?;
    SecretEntry::new(SERVICE, SESSION_ACCOUNT)?.restore_portable()?;
    SecretEntry::new(SERVICE, generation::ACCOUNT)?.restore_portable()?;
    crate::features::host::displays::transfer_preferences(false)?;
    Ok(())
}

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::account::api::{ClientIdentity, DeviceInitRequest};

mod assist;
pub(crate) use assist::AssistCodeStore;

// Stable credential namespace; independent of product and executable names.
const SERVICE: &str = "com.openuuyc.session";
const SESSION_ACCOUNT: &str = "default-nrd-login";
const IDENTITY_ACCOUNT: &str = "native-device-identity";
const SESSION_SCHEMA: u8 = 2;
const IDENTITY_SCHEMA: u8 = 2;

#[derive(Clone, Serialize, Deserialize)]
pub struct LoginSession {
    schema: u8,
    token: String,
    user_id: String,
    nickname: String,
}

impl LoginSession {
    pub fn new(
        token: impl Into<String>,
        user_id: impl Into<String>,
        nickname: impl Into<String>,
    ) -> Result<Self> {
        let session = Self {
            schema: SESSION_SCHEMA,
            token: token.into(),
            user_id: user_id.into(),
            nickname: nickname.into(),
        };
        session.validate_schema()?;
        Ok(session)
    }

    pub(crate) fn generation(&self) -> String {
        use sha2::{Digest, Sha256};
        format!(
            "{:x}",
            Sha256::digest(format!("{}\0{}", self.user_id, self.token))
        )
    }
    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    pub fn nickname(&self) -> &str {
        &self.nickname
    }

    fn validate_schema(&self) -> Result<()> {
        if self.schema != SESSION_SCHEMA {
            bail!("unsupported saved login-session schema: {}", self.schema);
        }
        if self.token.is_empty() || self.user_id.is_empty() {
            bail!("saved login session is incomplete");
        }
        Ok(())
    }
}

impl fmt::Debug for LoginSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginSession")
            .field("schema", &self.schema)
            .field("token", &"***REDACTED***")
            .field("user_id", &"***REDACTED***")
            .field("nickname", &"***REDACTED***")
            .finish()
    }
}

pub trait SessionStore {
    fn load(&self) -> Result<Option<LoginSession>>;
    fn save(&self, session: &LoginSession) -> Result<()>;
    fn clear(&self) -> Result<()>;
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct NativeIdentity {
    schema: u8,
    client_id: String,
    device_id: String,
    system_id: String,
    machine_guid: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    controllable: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("裝置註冊已變更，請重新掃碼或使用簡訊登入")]
pub(crate) struct RegistrationChanged;

/// 伺服器可能在舊裝置被移除後重新分配 ID。只有本人重新登入才可採用新 ID。
#[derive(Clone, PartialEq)]
pub(crate) struct Registration {
    pub identity: NativeIdentity,
    pub previous: Option<NativeIdentity>,
}

impl Registration {
    pub fn current(identity: NativeIdentity) -> Self {
        Self {
            identity,
            previous: None,
        }
    }

    pub fn original(&self) -> &NativeIdentity {
        self.previous.as_ref().unwrap_or(&self.identity)
    }
    pub fn into_current(self) -> Result<NativeIdentity> {
        if self.previous.is_some() {
            return Err(RegistrationChanged.into());
        }
        Ok(self.identity)
    }
}

impl NativeIdentity {
    pub fn generate() -> Result<Self> {
        let hardware = crate::platform::device_profile::Hardware::read()?;
        Ok(Self {
            schema: IDENTITY_SCHEMA,
            client_id: Uuid::new_v4().to_string(),
            device_id: String::new(),
            system_id: hardware.system_uuid,
            machine_guid: hardware.machine_guid,
            name: None,
            controllable: false,
        })
    }

    pub fn client_identity(&self) -> Result<ClientIdentity> {
        self.validate_schema()?;
        ClientIdentity::new(&self.client_id, &self.device_id, &self.system_id)
    }

    pub(crate) fn registration_response(&self, sent: &Self, id: &str) -> Result<Registration> {
        // 名稱和允許被控的設定可以在請求途中改變，安裝與裝置身分則必須完全相同。
        anyhow::ensure!(
            self.client_id == sent.client_id
                && self.system_id == sent.system_id
                && self.machine_guid == sent.machine_guid
                && self.device_id == sent.device_id,
            "註冊請求所屬身分已改變，未套用舊回應"
        );
        let mut identity = self.clone();
        identity.complete_registration(id)?;
        let changed = !self.device_id.is_empty() && self.device_id != id;
        anyhow::ensure!(
            !changed || cfg!(target_os = "macos"),
            "裝置資料回報返回了不同的註冊身分，未覆蓋現有裝置"
        );
        Ok(Registration {
            identity,
            previous: changed.then(|| self.clone()),
        })
    }

    pub(crate) fn set_controllable(&mut self, value: bool) {
        self.controllable = value;
    }
    pub(crate) fn same_registration_settings(&self, other: &Self) -> bool {
        self.name == other.name && self.controllable == other.controllable
    }

    pub(crate) fn set_device_name(&mut self, value: String) {
        self.name = Some(value);
    }

    pub(crate) fn suggested_name(&self) -> String {
        short_device_name(&self.client_id)
    }

    pub(crate) fn device_init_request(
        &self,
        hardware: &crate::platform::device_profile::Hardware,
    ) -> Result<DeviceInitRequest> {
        self.validate_schema()?;
        anyhow::ensure!(
            self.system_id.eq_ignore_ascii_case(&hardware.system_uuid)
                && self
                    .machine_guid
                    .eq_ignore_ascii_case(&hardware.machine_guid),
            "本機身分與註冊記錄不一致，需要明確重新註冊，未覆蓋原身分或登入資訊"
        );
        Ok(DeviceInitRequest {
            name: self.name.clone().unwrap_or_else(|| hardware.name.clone()),
            client_id: self.client_id.clone(),
            system_id: self.system_id.clone(),
            #[cfg(not(target_os = "macos"))]
            machine_guid: self.machine_guid.clone(),
            os: hardware.os.clone(),
            #[cfg(not(target_os = "macos"))]
            base_board: hardware.base_board.clone(),
            cpu: hardware.cpu.clone(),
            video: hardware.video.clone(),
            mac: hardware.mac.clone(),
            #[cfg(not(target_os = "macos"))]
            memory: hardware.memory,
            #[cfg(not(target_os = "macos"))]
            screen: hardware.screen.clone(),
            #[cfg(target_os = "macos")]
            macos: crate::account::api::MacDeviceInfo {
                system_name: "macOS",
                system_version: hardware.system_version.clone(),
                model_identifier: hardware.base_board.clone(),
                model: hardware.model.clone(),
                model_number: hardware.model_number.clone(),
                memory: hardware.memory_description.clone(),
                resolution: hardware.screen.clone(),
                dpi: hardware.dpi,
            },
            platform: crate::protocol::peer_platform::LOCAL_ACCOUNT_PLATFORM,
            controllable: self.controllable,
        })
    }

    pub fn complete_registration(&mut self, device_id: impl Into<String>) -> Result<()> {
        let device_id = device_id.into();
        let valid = device_id.len() == 16
            && device_id
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
        if !valid {
            bail!("device initialization returned an invalid device_id");
        }
        self.device_id = device_id;
        self.validate_schema()
    }

    fn validate_schema(&self) -> Result<()> {
        if self.schema != IDENTITY_SCHEMA {
            bail!("本機裝置註冊記錄需要重新增立，未修改現有帳號登入");
        }
        Uuid::parse_str(&self.client_id).context("saved client_id is not a UUID")?;
        if self.system_id.is_empty() || self.machine_guid.is_empty() {
            bail!("saved native identity has an empty system_id");
        }
        if self.device_id.is_empty() {
            Uuid::parse_str(&self.system_id)
                .context("unregistered device has a non-UUID system_id")?;
        } else {
            let valid_device_id = self.device_id.len() == 16
                && self
                    .device_id
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
            if !valid_device_id {
                bail!("saved device_id has an invalid format");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
fn test_identity() -> NativeIdentity {
    NativeIdentity {
        schema: IDENTITY_SCHEMA,
        client_id: Uuid::new_v4().to_string(),
        device_id: String::new(),
        system_id: Uuid::new_v4().to_string(),
        machine_guid: Uuid::new_v4().to_string(),
        name: Some("測試裝置".into()),
        controllable: true,
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn changed_registration_requires_verified_login_and_unchanged_records() -> Result<()> {
    let initial = test_identity();
    let old = initial
        .registration_response(&initial, "aaaaaaaaaaaaaaaa")?
        .into_current()?;
    let unchanged = old.registration_response(&old, "aaaaaaaaaaaaaaaa")?;
    assert_eq!(unchanged.into_current()?, old);
    let pending = old.registration_response(&old, "bbbbbbbbbbbbbbbb")?;
    assert!(
        pending
            .clone()
            .into_current()
            .unwrap_err()
            .is::<RegistrationChanged>()
    );
    assert_eq!(pending.previous.as_ref(), Some(&old));
    assert_eq!(pending.identity.device_id, "bbbbbbbbbbbbbbbb");
    assert_eq!(pending.identity.client_id, old.client_id);
    assert!(pending.identity.same_registration_settings(&old));
    assert!(
        old.registration_response(&initial, "bbbbbbbbbbbbbbbb")
            .is_err()
    );
    assert!(old.registration_response(&old, "invalid").is_err());

    let identities = KeyringIdentityStore {
        entry: SecretEntry::mock(),
    };
    let sessions = KeyringSessionStore {
        entry: SecretEntry::mock(),
    };
    let before = LoginSession::new("fixture-a", "test-account", "")?;
    let after = LoginSession::new("fixture-b", "test-account", "")?;
    identities.save(&old)?;
    sessions.save(&before)?;
    // 取得候選 ID 後取消或驗證失敗，不會變更任一筆記錄。
    drop(old.registration_response(&old, "bbbbbbbbbbbbbbbb")?);
    assert_eq!(identities.load_existing()?.as_ref(), Some(&old));
    assert_eq!(sessions.load()?.unwrap().generation(), before.generation());
    assert!(!sessions.save_if_matches(None, &after, &pending, &identities)?);
    let mut changed = old.clone();
    changed.set_device_name("另一個程序".into());
    identities.save(&changed)?;
    assert!(!sessions.save_if_matches(Some(&before), &after, &pending, &identities)?);
    assert_eq!(identities.load_existing()?, Some(changed));
    assert_eq!(sessions.load()?.unwrap().generation(), before.generation());

    identities.save(&old)?;
    let failed = identities.commit_registration(&pending, || {
        assert_eq!(
            identities.load_existing_unlocked()?.as_ref(),
            Some(&pending.identity)
        );
        bail!("模擬鑰匙圈拒絕寫入登入資料")
    });
    assert!(failed.is_err());
    assert_eq!(identities.load_existing()?.as_ref(), Some(&old));
    assert_eq!(sessions.load()?.unwrap().generation(), before.generation());
    assert!(sessions.save_if_matches(Some(&before), &after, &pending, &identities)?);
    assert_eq!(identities.load_existing()?, Some(pending.identity));
    assert_eq!(sessions.load()?.unwrap().generation(), after.generation());
    Ok(())
}

#[cfg(test)]
#[test]
fn registration_preserves_local_os_and_existing_identity() -> Result<()> {
    let mut id = test_identity();
    let (os, platform) = if cfg!(target_os = "macos") {
        ("macOS 26.1", 4)
    } else {
        ("test OS", 1)
    };
    let hardware = crate::platform::device_profile::Hardware {
        system_uuid: id.system_id.clone(),
        machine_guid: id.machine_guid.clone(),
        os: os.into(),
        cpu: "Apple M2".into(),
        video: vec!["Apple M2".into()],
        memory: 16384,
        base_board: "Mac14,3".into(),
        screen: "3840x2160".into(),
        #[cfg(target_os = "macos")]
        system_version: "26.1".into(),
        #[cfg(target_os = "macos")]
        model: "Mac mini".into(),
        #[cfg(target_os = "macos")]
        model_number: "TEST/A".into(),
        #[cfg(target_os = "macos")]
        memory_description: "16 GB".into(),
        #[cfg(target_os = "macos")]
        dpi: 163,
        ..Default::default()
    };
    let body = serde_json::to_value(id.device_init_request(&hardware)?)?;
    assert_eq!(body["platform"], platform);
    assert_eq!(body["os"], hardware.os);
    assert_eq!(body["client_id"], id.client_id);
    assert_eq!(body["system_id"], id.system_id);
    assert_eq!(body["name"], "測試裝置");
    assert_eq!(body["controllable"], true);
    #[cfg(target_os = "macos")]
    {
        assert_eq!(body["system_name"], "macOS");
        assert_eq!(body["system_version"], "26.1");
        assert_eq!(body["model_identifier"], "Mac14,3");
        assert_eq!(body["model"], "Mac mini");
        assert_eq!(body["model_number"], "TEST/A");
        assert_eq!(body["memory"], "16 GB");
        assert_eq!(body["resolution"], "3840x2160");
        assert_eq!(body["dpi"], 163);
        assert_eq!(body["video"], serde_json::json!(["Apple M2"]));
        for name in ["machine_guid", "base_board", "screen", "macos"] {
            assert!(body.get(name).is_none());
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        assert_eq!(body["memory"], 16384);
        assert_eq!(body["screen"], "3840x2160");
        assert_eq!(body["base_board"], "Mac14,3");
        assert_eq!(body["machine_guid"], id.machine_guid);
    }
    id.complete_registration("0123456789abcdef")?;
    let refreshed = serde_json::to_value(id.device_init_request(&hardware)?)?;
    assert_eq!(refreshed, body);
    Ok(())
}

fn short_device_name(identity: &str) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(identity.as_bytes());
    // Stable installation identity; unrelated to account, MAC or build hash.
    format!(
        "OU-{:02X}{:02X}{:02X}{:02X}",
        hash[0], hash[1], hash[2], hash[3]
    )
}

impl fmt::Debug for NativeIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeIdentity")
            .field("schema", &self.schema)
            .field("client_id", &"***REDACTED***")
            .field("device_id", &"***REDACTED***")
            .field("system_id", &"***REDACTED***")
            .field("name", &"***REDACTED***")
            .finish()
    }
}

pub struct KeyringSessionStore {
    entry: SecretEntry,
}

pub struct KeyringIdentityStore {
    entry: SecretEntry,
}

impl KeyringIdentityStore {
    pub fn new() -> Result<Self> {
        generation::ensure()?;
        let entry = SecretEntry::new(SERVICE, IDENTITY_ACCOUNT)
            .context("native secure credential store is unavailable")?;
        Ok(Self { entry })
    }

    pub fn load_or_create(&self) -> Result<NativeIdentity> {
        let _lock = credential_store_lock("identity.lock")?;
        self.load_or_create_unlocked()
    }

    /// Verification must never create a replacement identity as a side effect.
    pub(crate) fn load_existing(&self) -> Result<Option<NativeIdentity>> {
        let _lock = credential_store_lock("identity.lock")?;
        self.load_existing_unlocked()
    }

    fn load_existing_unlocked(&self) -> Result<Option<NativeIdentity>> {
        match self.entry.get_secret() {
            Ok(bytes) => {
                let identity: NativeIdentity =
                    serde_json::from_slice(&bytes).context("saved native identity is invalid")?;
                identity.validate_schema()?;
                Ok(Some(identity))
            }
            Err(KeyringError::NoEntry) => Ok(None),
            Err(error) => Err(error).context("failed to read native identity"),
        }
    }

    fn load_or_create_unlocked(&self) -> Result<NativeIdentity> {
        if let Some(identity) = self.load_existing_unlocked()? {
            return Ok(identity);
        }
        let identity = NativeIdentity::generate()?;
        self.save_unlocked(&identity)?;
        Ok(identity)
    }

    // 登入時先鎖定工作階段，再鎖定裝置。兩個鎖都只在本機讀寫期間持有。
    fn commit_registration(
        &self,
        registration: &Registration,
        save_session: impl FnOnce() -> Result<()>,
    ) -> Result<bool> {
        let _lock = credential_store_lock("identity.lock")?;
        if self.load_existing_unlocked()?.as_ref() != Some(registration.original()) {
            return Ok(false);
        }
        if let Some(previous) = &registration.previous {
            self.save_unlocked(&registration.identity)?;
            if let Err(error) = save_session() {
                self.save_unlocked(previous)
                    .context("無法還原登入前的裝置身分")?;
                return Err(error);
            }
        } else {
            save_session()?;
        }
        Ok(true)
    }
    pub fn save(&self, identity: &NativeIdentity) -> Result<()> {
        let _lock = credential_store_lock("identity.lock")?;
        self.save_unlocked(identity)
    }

    pub(crate) fn replace_if_matches(
        &self,
        expected: &NativeIdentity,
        updated: &NativeIdentity,
    ) -> Result<bool> {
        let _lock = credential_store_lock("identity.lock")?;
        if self.load_or_create_unlocked()? != *expected {
            return Ok(false);
        }
        self.save_unlocked(updated)?;
        Ok(true)
    }

    fn save_unlocked(&self, identity: &NativeIdentity) -> Result<()> {
        identity.validate_schema()?;
        let bytes = serde_json::to_vec(identity).context("failed to serialize native identity")?;
        self.entry
            .set_secret(&bytes)
            .context("failed to save native identity")
    }
}

impl KeyringSessionStore {
    pub fn new() -> Result<Self> {
        generation::ensure()?;
        let entry = SecretEntry::new(SERVICE, SESSION_ACCOUNT)
            .context("native secure credential store is unavailable")?;
        Ok(Self { entry })
    }

    /// An old room/API completion must not erase a newer QR login. The lock
    /// serializes compare/delete with save across GUI and CLI processes; it
    /// contains no credentials and is never held across a network await.
    pub fn clear_if_matches(&self, expected: &LoginSession) -> Result<bool> {
        let _lock = session_store_lock()?;
        if self.load_unlocked()?.is_some_and(|current| {
            current.user_id == expected.user_id && current.token == expected.token
        }) {
            self.clear_unlocked()?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn save_if_matches(
        &self,
        expected: Option<&LoginSession>,
        next: &LoginSession,
        registration: &Registration,
        identities: &KeyringIdentityStore,
    ) -> Result<bool> {
        let _lock = session_store_lock()?;
        let current = self.load_unlocked()?;
        let matches = match (current.as_ref(), expected) {
            (None, None) => true,
            (Some(current), Some(expected)) => {
                current.user_id == expected.user_id && current.token == expected.token
            }
            _ => false,
        };
        if !matches {
            return Ok(false);
        }
        next.validate_schema()?;
        identities.commit_registration(registration, || self.save_session_unlocked(next))
    }

    fn save_session_unlocked(&self, session: &LoginSession) -> Result<()> {
        session.validate_schema()?;
        let bytes = serde_json::to_vec(session).context("failed to serialize login session")?;
        self.entry
            .set_secret(&bytes)
            .context("failed to save login session in native secure credential store")
    }

    fn load_unlocked(&self) -> Result<Option<LoginSession>> {
        let bytes = match self.entry.get_secret() {
            Ok(bytes) => bytes,
            Err(KeyringError::NoEntry) => return Ok(None),
            Err(error) => {
                return Err(error).context("failed to read native secure credential store");
            }
        };
        let session: LoginSession =
            serde_json::from_slice(&bytes).context("saved login session is not valid JSON")?;
        session.validate_schema()?;
        Ok(Some(session))
    }

    fn clear_unlocked(&self) -> Result<()> {
        match self.entry.delete_credential() {
            Ok(()) | Err(KeyringError::NoEntry) => Ok(()),
            Err(error) => {
                Err(error).context("failed to clear login session from secure credential store")
            }
        }
    }
}

fn session_store_lock() -> Result<std::fs::File> {
    credential_store_lock("session.lock")
}

fn credential_store_lock(filename: &str) -> Result<std::fs::File> {
    let base = crate::platform::paths::local_app_data()
        .context("使用者資料夾不可用，無法協調登入狀態儲存")?;

    let directory = if crate::platform::host_service::vault::applies()? {
        crate::platform::host_service::vault::root()?
    } else {
        base.join("openuuyc")
    };
    std::fs::create_dir_all(&directory).context("create session coordination directory")?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);

    let lock = options
        .open(directory.join(filename))
        .context("open session coordination lock")?;
    lock.lock().context("lock session credential transaction")?;
    Ok(lock)
}

impl SessionStore for KeyringSessionStore {
    fn load(&self) -> Result<Option<LoginSession>> {
        let _lock = session_store_lock()?;
        self.load_unlocked()
    }

    fn save(&self, session: &LoginSession) -> Result<()> {
        let _lock = session_store_lock()?;
        self.save_session_unlocked(session)
    }

    fn clear(&self) -> Result<()> {
        let _lock = session_store_lock()?;
        self.clear_unlocked()
    }
}
