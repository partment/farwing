//! Default endpoints belong to the interactive user, not the SYSTEM resident.
//! A durable lease restores only defaults that still point at our own device.
use super::super::{
    components::files,
    host_service::{pipe::Handle, process, vault},
};
use anyhow::{Context, Result, ensure};
use std::{marker::PhantomData, path::PathBuf, rc::Rc};
use windows::{
    Win32::{
        Foundation::{ERROR_NOT_FOUND, HANDLE, HLOCAL, LocalFree, PROPERTYKEY},
        Media::Audio::{Endpoints::IAudioEndpointVolume, *},
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, ImpersonateLoggedOnUser,
            RevertToSelf, TOKEN_USER, TokenUser,
        },
        System::{
            Com::{
                StructuredStorage::{PropVariantClear, PropVariantToString},
                *,
            },
            RemoteDesktop::WTSQueryUserToken,
            Threading::GetCurrentProcessId,
        },
    },
    core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR},
};

windows::core::imp::define_interface!(Policy, PolicyVtbl, 0xf8679f50_850a_41cf_9c72_430f290290c8);
#[repr(C)]
pub struct PolicyVtbl {
    base: IUnknown_Vtbl,
    // IPolicyConfig's ten methods preceding SetDefaultEndpoint are unused.
    unused: [usize; 10],
    set_default: unsafe extern "system" fn(*mut core::ffi::c_void, PCWSTR, ERole) -> HRESULT,
}
windows::core::imp::interface_hierarchy!(Policy, IUnknown);
const POLICY: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
const MATCHING_DEVICE: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa8b865dd_2e3d_4094_ad97_e593a70c75d6),
    pid: 8,
};
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn id(device: &IMMDevice) -> Result<String> {
    let raw = unsafe { device.GetId()? };
    let result = unsafe { raw.to_string() };
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    Ok(result?)
}
fn ours(device: &IMMDevice) -> Result<bool> {
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ)?;
        let mut value = store.GetValue(&MATCHING_DEVICE)?;
        let mut text = [0u16; 256];
        let result = PropVariantToString(&value, &mut text);
        let _ = PropVariantClear(&mut value);
        result?;
        Ok(String::from_utf16_lossy(
            &text[..text.iter().position(|c| *c == 0).unwrap_or(text.len())],
        )
        .eq_ignore_ascii_case(r"ROOT\OPENUUYC_AUDIO"))
    }
}
pub(super) struct Scope {
    pub(super) impersonated: bool,
    pub(super) apartment: bool,
}
impl Drop for Scope {
    fn drop(&mut self) {
        unsafe {
            if self.apartment {
                CoUninitialize();
            }
            if self.impersonated {
                let _ = RevertToSelf();
            }
        }
    }
}
pub(super) struct User {
    token: Option<Handle>,
    sid: String,
    // COM and impersonation scopes must stay on their owning worker thread.
    _thread: PhantomData<Rc<()>>,
}
impl User {
    pub fn current() -> Result<Self> {
        let mut sid = vault::sid(unsafe { GetCurrentProcessId() })?;
        let system = sid == "S-1-5-18";
        let token = if system {
            let mut raw = HANDLE::default();
            unsafe { WTSQueryUserToken(process::active_session(), &mut raw) }
                .context("目前沒有可設定預設麥克風的登入使用者")?;
            let token = Handle(raw);
            let mut needed = 0;
            unsafe {
                let _ = GetTokenInformation(raw, TokenUser, None, 0, &mut needed);
            }
            ensure!(needed > 0 && needed < 65536, "音訊使用者身分無效");
            let mut buffer = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
            unsafe {
                GetTokenInformation(
                    raw,
                    TokenUser,
                    Some(buffer.as_mut_ptr().cast()),
                    needed,
                    &mut needed,
                )?;
                let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
                let mut text = windows::core::PWSTR::null();
                ConvertSidToStringSidW(user.User.Sid, &mut text)?;
                let value = text.to_string();
                LocalFree(Some(HLOCAL(text.0.cast())));
                sid = value?;
            }
            Some(token)
        } else {
            None
        };
        Ok(Self {
            token,
            sid,
            _thread: PhantomData,
        })
    }
    pub(super) fn with<T>(
        &self,
        f: impl FnOnce(IMMDeviceEnumerator, Policy) -> Result<T>,
    ) -> Result<T> {
        let mut scope = Scope {
            impersonated: false,
            apartment: false,
        };
        if let Some(token) = &self.token {
            unsafe { ImpersonateLoggedOnUser(token.0)? };
            scope.impersonated = true;
        }
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.0 != 0x80010106u32 as i32 {
            hr.ok()?;
            scope.apartment = true;
        }
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        let policy: Policy = unsafe { CoCreateInstance(&POLICY, None, CLSCTX_ALL)? };
        if scope.impersonated {
            for object in [enumerator.cast::<IUnknown>()?, policy.cast::<IUnknown>()?] {
                let result = unsafe {
                    CoSetProxyBlanket(
                        &object,
                        u32::MAX,
                        u32::MAX,
                        None,
                        RPC_C_AUTHN_LEVEL_DEFAULT,
                        RPC_C_IMP_LEVEL_IMPERSONATE,
                        None,
                        EOAC_DYNAMIC_CLOAKING,
                    )
                };
                // In-process implementations have no COM proxy. Their calls
                // execute inside the same bounded impersonation scope.
                if let Err(error) = result {
                    if error.code().0 != 0x80004002u32 as i32 {
                        return Err(error.into());
                    }
                }
            }
        }
        f(enumerator, policy)
    }
}
#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Role {
    flow: i32,
    role: i32,
    original: String,
    #[serde(default)]
    target: Option<String>,
}
#[derive(serde::Serialize, serde::Deserialize)]
struct Record {
    roles: Vec<Role>,
}
impl Record {
    fn load(path: &std::path::Path) -> Result<Self> {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(32768)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() < 32768, "音訊恢復記錄過大");
        let record: Self = serde_json::from_slice(&bytes)?;
        ensure!(
            record.roles.len() <= 6
                && record.roles.iter().all(|r| (0..=1).contains(&r.flow)
                    && (0..=2).contains(&r.role)
                    && r.original.len() < 4096),
            "音訊恢復記錄無效"
        );
        Ok(record)
    }
}
pub(crate) struct Defaults {
    user: Rc<User>,
    record: Record,
    journal: Option<PathBuf>,
    watch: Option<super::defaults_watch::Watch>,
}
fn current(e: &IMMDeviceEnumerator, flow: EDataFlow, role: ERole) -> Result<Option<IMMDevice>> {
    match unsafe { e.GetDefaultAudioEndpoint(flow, role) } {
        Ok(device) => Ok(Some(device)),
        Err(error) if error.code() == ERROR_NOT_FOUND.to_hresult() => Ok(None),
        Err(error) => Err(error.into()),
    }
}
/// 只在持有静音时监听播放设备变更。通知回调不操作设备。
pub(crate) fn speaker_changes() -> Result<impl Fn() -> bool> {
    let watch = super::defaults_watch::Watch::new(Rc::new(User::current()?))?;
    Ok(move || {
        let (overflow, changes) = watch.drain();
        overflow || changes.iter().any(|c| c.flow == eRender.0 && c.role == eConsole.0)
    })
}
/// 交互用户的默认播放设备和它现在是否静音；没有播放设备时为 None。
pub(crate) fn default_speaker() -> Result<Option<(String, bool)>> {
    User::current()?.with(|e, _| {
        let Some(device) = current(&e, eRender, eConsole)? else {
            return Ok(None);
        };
        let volume: IAudioEndpointVolume = unsafe { device.Activate(CLSCTX_ALL, None)? };
        let muted = unsafe { volume.GetMute()? }.as_bool();
        Ok(Some((id(&device)?, muted)))
    })
}
/// 按设备 ID 设静音，不跟着默认设备走：恢复时要回到当初静音的那一台。
/// 端点音量属于设备，不用扮演用户；开机后还没人登录时也能恢复。
pub(crate) fn set_speaker_mute(device: &str, mute: bool) -> Result<()> {
    let _apartment = super::super::loopback::Apartment::new()?;
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDevice(PCWSTR(wide(device).as_ptr()))?;
        let volume: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None)?;
        volume.SetMute(mute, std::ptr::null())?;
        ensure!(volume.GetMute()?.as_bool() == mute, "播放裝置未切換靜音狀態");
    }
    Ok(())
}
impl Defaults {
    pub fn recover_defaults() -> Result<()> {
        // Recovery must not require an audio endpoint when no lease exists.
        Self::recover("speakers")?;
        Self::recover("microphone")
    }
    pub(crate) fn ensure_recovered() -> Result<()> {
        Self::recover_defaults()?;
        Self::recover("install")?;
        let directory = vault::root()?
            .parent()
            .context("音訊恢復資料夾無效")?
            .join("audio-defaults");
        files::reject_reparse(&directory)?;
        if !directory.exists() {
            return Ok(());
        }
        for entry in std::fs::read_dir(directory)? {
            let path = entry?.path();
            files::reject_reparse(&path)?;
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                ensure!(
                    Record::load(&path)?.roles.is_empty(),
                    "其他Windows使用者仍有音訊裝置待恢復，請完成恢復後再清除資料"
                );
            }
        }
        Ok(())
    }
    fn recover(purpose: &str) -> Result<()> {
        let user = Rc::new(User::current()?);
        let path = vault::root()?
            .parent()
            .context("音訊恢復資料夾無效")?
            .join("audio-defaults")
            .join(format!("{purpose}-{}.json", user.sid));
        files::reject_reparse(path.parent().unwrap())?;
        files::reject_reparse(&path)?;
        if !path.exists() {
            return Ok(());
        }
        let record = Record::load(&path)?;
        Self {
            user,
            record,
            journal: Some(path),
            watch: None,
        }
        .restore()
    }
    pub fn snapshot() -> Result<Self> {
        Self::capture(None)
    }
    pub(crate) fn wait_for_install(&self) -> Result<()> {
        // PnP readiness precedes AudioEndpointBuilder publication and default
        // selection. Restore defaults only after that asynchronous phase settles.
        self.user.with(|e, _| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut previous = None;
            let mut settled = std::time::Instant::now();
            loop {
                let mut state = Vec::new();
                let mut ready = true;
                for flow in [eRender, eCapture] {
                    let devices = unsafe { e.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)? };
                    let mut own = Vec::new();
                    for index in 0..unsafe { devices.GetCount()? } {
                        let device = unsafe { devices.Item(index)? };
                        if ours(&device).unwrap_or(false) {
                            own.push(id(&device)?);
                        }
                    }
                    ready &= own.len() == 1;
                    state.extend(own);
                    for role in [eConsole, eMultimedia, eCommunications] {
                        state.push(
                            current(&e, flow, role)?
                                .as_ref()
                                .map(id)
                                .transpose()?
                                .unwrap_or_default(),
                        );
                    }
                }
                if !ready || previous.as_ref() != Some(&state) {
                    settled = std::time::Instant::now();
                    previous = Some(state);
                }
                if ready && settled.elapsed() >= std::time::Duration::from_millis(250) {
                    return Ok(());
                }
                ensure!(
                    std::time::Instant::now() < deadline,
                    "虛擬音訊端點未完成初始化，請檢查Windows音訊服務"
                );
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        })
    }
    fn capture(selection: Option<(bool, bool)>) -> Result<Self> {
        let user = Rc::new(User::current()?);
        let directory = vault::root()?
            .parent()
            .context("音訊恢復資料夾無效")?
            .join("audio-defaults");
        files::reject_reparse(directory.parent().unwrap())?;
        files::reject_reparse(&directory)?;
        std::fs::create_dir_all(&directory)?;
        files::secure_directory(&directory)?;
        let purpose = match selection {
            Some((true, false)) => "speakers",
            Some(_) => "microphone",
            None => "install",
        };
        let journal = directory.join(format!("{purpose}-{}.json", user.sid));
        files::reject_reparse(&journal)?;
        if journal.exists() {
            let record = Record::load(&journal)?;
            let mut previous = Self {
                user,
                record,
                journal: Some(journal),
                watch: None,
            };
            previous.restore()?;
            return Self::capture(selection);
        }
        let roles = user.with(|e, _| {
            let mut roles = Vec::new();
            for flow in [eRender, eCapture] {
                for role in [eConsole, eMultimedia, eCommunications] {
                    if selection.is_some_and(|(speakers, microphone)| {
                        if flow == eRender {
                            !speakers
                        } else {
                            !microphone
                        }
                    }) {
                        continue;
                    }
                    if let Some(device) = current(&e, flow, role)? {
                        roles.push(Role {
                            flow: flow.0,
                            role: role.0,
                            original: id(&device)?,
                            target: None,
                        });
                    }
                }
            }
            Ok(roles)
        })?;
        if let Some((speakers, microphone)) = selection {
            ensure!(
                roles.len() == 3 * (usize::from(speakers) + usize::from(microphone)),
                "目前使用者沒有完整的預設音訊裝置，無法安全臨時切換"
            );
        }
        let record = Record { roles };
        let temporary = journal.with_extension("tmp");
        files::reject_reparse(&temporary)?;
        {
            use std::io::Write;
            let mut file = std::fs::File::create(&temporary)?;
            file.write_all(&serde_json::to_vec(&record)?)?;
            file.sync_all()?;
        }
        std::fs::rename(&temporary, &journal)?;
        Ok(Self {
            user,
            record,
            journal: Some(journal),
            watch: None,
        })
    }
    pub fn for_connection(speakers: bool, microphone: bool) -> Result<Option<Self>> {
        if !speakers && !microphone {
            return Ok(None);
        }
        let mut lease = Self::capture(Some((speakers, microphone)))?;
        let user = lease.user.clone();
        let targets = user.with(|e, _| {
            let mut targets = Vec::new();
            for (flow, selected) in [(eRender, speakers), (eCapture, microphone)] {
                if !selected {
                    continue;
                }
                let devices = unsafe { e.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)? };
                let mut target = None;
                for index in 0..unsafe { devices.GetCount()? } {
                    let device = unsafe { devices.Item(index)? };
                    if ours(&device).unwrap_or(false) {
                        ensure!(target.is_none(), "本程式虛擬音訊端點不唯一");
                        target = Some(id(&device)?);
                    }
                }
                let target = target.context("找不到本程式虛擬音訊裝置")?;
                targets.push((flow, target));
            }
            Ok(targets)
        })?;
        for (flow, target) in &targets {
            for saved in &mut lease.record.roles {
                if saved.flow == flow.0 {
                    saved.target = Some(target.clone());
                }
            }
        }
        // The journal is administrator-owned; never write it while scoped to
        // the ordinary interactive user's token.
        lease.save()?;
        user.with(|e, policy| {
            for (flow, target) in targets {
                for role in [eConsole, eMultimedia, eCommunications] {
                    if current(&e, flow, role)?
                        .as_ref()
                        .map(id)
                        .transpose()?
                        .as_deref()
                        == Some(target.as_str())
                    {
                        continue;
                    }
                    unsafe {
                        (policy.vtable().set_default)(
                            policy.as_raw(),
                            PCWSTR(wide(&target).as_ptr()),
                            role,
                        )
                        .ok()?
                    };
                }
            }
            Ok(())
        })?;
        lease.watch = Some(super::defaults_watch::Watch::new(lease.user.clone())?);
        Ok(Some(lease))
    }
    fn save(&self) -> Result<()> {
        if let Some(path) = &self.journal {
            use std::io::Write;
            let temporary = path.with_extension("tmp");
            files::reject_reparse(&temporary)?;
            let mut file = std::fs::File::create(&temporary)?;
            file.write_all(&serde_json::to_vec(&self.record)?)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(temporary, path)?;
        }
        Ok(())
    }
    fn maintain(&mut self) -> Result<()> {
        let Some(watch) = &self.watch else {
            return Ok(());
        };
        let (overflow, changes) = watch.drain();
        let before = self.record.roles.len();
        // Once another selection is observed, that role is no longer ours,
        // even if the user later selects the virtual device again.
        self.record.roles.retain(|saved| {
            !overflow
                && !changes.iter().any(|change| {
                    change.flow == saved.flow
                        && change.role == saved.role
                        && change.id != saved.target
                })
        });
        if before != self.record.roles.len() {
            self.save()?;
        }
        Ok(())
    }
    pub fn restore(&mut self) -> Result<()> {
        self.maintain()?;
        let result = self.user.with(|e, policy| {
            let mut error = None;
            for saved in &self.record.roles {
                let result = (|| -> Result<()> {
                    let Some(device) = current(&e, EDataFlow(saved.flow), ERole(saved.role))?
                    else {
                        return Ok(());
                    };
                    let current_id = id(&device)?;
                    if current_id == saved.original
                        || !ours(&device).unwrap_or(false)
                        || saved
                            .target
                            .as_ref()
                            .is_some_and(|target| *target != current_id)
                    {
                        return Ok(());
                    }
                    let Ok(original) =
                        (unsafe { e.GetDevice(PCWSTR(wide(&saved.original).as_ptr())) })
                    else {
                        return Ok(());
                    };
                    if unsafe { original.GetState()? } != DEVICE_STATE_ACTIVE {
                        return Ok(());
                    }
                    unsafe {
                        (policy.vtable().set_default)(
                            policy.as_raw(),
                            PCWSTR(wide(&saved.original).as_ptr()),
                            ERole(saved.role),
                        )
                        .ok()?
                    };
                    Ok(())
                })();
                if let Err(failure) = result {
                    error = Some(failure);
                }
            }
            if let Some(error) = error {
                Err(error)
            } else {
                Ok(())
            }
        });
        if result.is_ok() {
            if let Some(path) = &self.journal {
                std::fs::remove_file(path)?;
            }
            self.journal = None;
            self.record.roles.clear();
        }
        result
    }
}

impl Drop for Defaults {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            tracing::warn!(%error,"audio defaults restoration incomplete");
        }
    }
}

#[derive(Default)]
pub(crate) struct Routing {
    speaker: Option<Defaults>,
    microphone: Option<Defaults>,
}
impl Routing {
    pub fn apply(&mut self, speakers: bool, microphone: bool) -> Result<()> {
        self.maintain()?;
        // Each direction owns its own snapshot. Changing one must not bounce
        // the other direction or reclaim a role the user changed manually.
        for (slot, wanted, render) in [
            (&mut self.speaker, speakers, true),
            (&mut self.microphone, microphone, false),
        ] {
            if wanted && slot.is_none() {
                *slot = Defaults::for_connection(render, !render)?;
            } else if !wanted {
                if let Some(lease) = slot {
                    lease.restore()?;
                }
                *slot = None;
            }
        }
        Ok(())
    }
    pub fn maintain(&mut self) -> Result<()> {
        for lease in [&mut self.speaker, &mut self.microphone]
            .into_iter()
            .flatten()
        {
            lease.maintain()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, Result, ensure};
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };

    /// 本机默认喇叭会静音约一秒，期间放一段很小声的测试音；只在真实桌面手动跑。
    /// 静音作用在 loopback 采集点之后，主控端照样听得到。
    #[test]
    #[ignore = "mutes the default speaker for about a second"]
    fn loopback_still_hears_a_muted_speaker() -> Result<()> {
        let (device, was_muted) = super::default_speaker()?.context("沒有預設播放裝置")?;
        super::set_speaker_mute(&device, true)?;
        let muted = super::default_speaker()?.is_some_and(|(id, muted)| id == device && muted);
        let peak = tone_peak();
        super::set_speaker_mute(&device, was_muted)?;
        let peak = peak?;
        eprintln!("muted={muted} peak={peak}");
        ensure!(muted, "預設喇叭沒有進入靜音");
        ensure!(peak > 0.005, "靜音後 loopback 只錄到峰值 {peak}");
        Ok(())
    }

    /// 在默认喇叭上放 0.8 秒 440 Hz（约 -26 dBFS），同时用桌面声音采集录下来，返回录到的峰值。
    fn tone_peak() -> Result<f32> {
        let peak = Arc::new(AtomicU32::new(0));
        let seen = peak.clone();
        let devices = crate::platform::loopback::Devices::new()?;
        let endpoint = devices.endpoint(None)?.context("沒有預設播放裝置")?;
        // 正浮点数的位模式和数值同序，直接比位就是比大小。
        let _capture = crate::platform::loopback::open(
            &endpoint,
            Arc::new(move |block, _| {
                let max = block.iter().fold(0f32, |max, value| max.max(value.abs()));
                seen.fetch_max(max.to_bits(), Ordering::Relaxed);
            }),
        )?;
        let output = cpal::default_host()
            .default_output_device()
            .context("找不到預設播放裝置")?;
        let config = output.default_output_config()?;
        ensure!(
            config.sample_format() == cpal::SampleFormat::F32,
            "測試音只寫 f32 輸出"
        );
        let config: cpal::StreamConfig = config.into();
        let channels = usize::from(config.channels);
        let step = 440.0 / config.sample_rate as f32;
        let mut phase = 0f32;
        let stream = output.build_output_stream(
            config,
            move |data: &mut [f32], _| {
                for frame in data.chunks_mut(channels) {
                    frame.fill((phase * std::f32::consts::TAU).sin() * 0.05);
                    phase = (phase + step).fract();
                }
            },
            |error| tracing::warn!(%error, "test tone failed"),
            None,
        )?;
        stream.play()?;
        std::thread::sleep(std::time::Duration::from_millis(800));
        drop(stream);
        Ok(f32::from_bits(peak.load(Ordering::Relaxed)))
    }
}
