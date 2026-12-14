use crate::platform::wallpaper;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    ffi::{CStr, OsStr},
    io::Read,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
};

unsafe extern "C" {
    fn fw_computer_name(name: *mut u8, capacity: usize) -> bool;
    fn fw_wallpaper_path(path: *mut u8, capacity: usize) -> bool;
    fn fw_wallpaper_pixels(
        bytes: *const u8,
        count: usize,
        rgba: *mut u8,
        limit: u32,
        width: *mut u32,
        height: *mut u32,
    ) -> bool;
}
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Hardware {
    pub name: String,
    pub system_uuid: String,
    pub machine_guid: String,
    pub os: String,
    pub base_board: String,
    pub cpu: String,
    pub video: Vec<String>,
    pub mac: String,
    pub memory: i64,
    pub screen: String,
    pub errors: Vec<String>,
}

/// Namespace of the system UUID derived from the machine ID.
const SYSTEM_NAMESPACE: uuid::Uuid = uuid::Uuid::from_u128(0x3f0e6f7c_8a5b_4d2e_9c61_0b7e4a2d9f15);
fn sysctl(name: &str) -> String {
    std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", name])
        .output()
        .ok()
        .filter(|r| r.status.success())
        .map(|r| String::from_utf8_lossy(&r.stdout).trim().to_owned())
        .unwrap_or_default()
}
pub(crate) fn legacy_hostname() -> String {
    sysctl("kern.hostname")
}

pub(crate) fn computer_name() -> Result<String> {
    // The local network hostname transliterates non-ASCII names and replaces spaces.
    let mut bytes = [0; 1024];
    if unsafe { fw_computer_name(bytes.as_mut_ptr(), bytes.len()) } {
        let name = CStr::from_bytes_until_nul(&bytes)?.to_str()?.trim();
        if !name.is_empty() {
            return Ok(name.to_owned());
        }
    }
    let name = legacy_hostname();
    Ok(if name.is_empty() { "Mac".into() } else { name })
}
fn installation_id() -> Result<uuid::Uuid> {
    let path = crate::platform::paths::require_local_app_data()?.join(crate::APP_NAME);
    std::fs::create_dir_all(&path)?;
    let file = path.join("installation.uuid");
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(file)?;
    f.lock()?;
    use std::io::{Read, Write};
    let mut id = String::new();
    f.read_to_string(&mut id)?;
    if id.is_empty() {
        id = uuid::Uuid::new_v4().to_string();
        f.write_all(id.as_bytes())?;
        f.sync_data()?;
    }
    uuid::Uuid::parse_str(&id).context("安裝識別碼格式錯誤")
}
impl Hardware {
    pub fn read() -> Result<Self> {
        let id = installation_id()?;
        let cpu = sysctl("machdep.cpu.brand_string");
        Ok(Self {
            name: computer_name()?,
            system_uuid: uuid::Uuid::new_v5(&SYSTEM_NAMESPACE, id.as_bytes())
                .to_string()
                .to_uppercase(),
            machine_guid: id.to_string(),
            os: format!("macOS {}", sysctl("kern.osproductversion")),
            base_board: sysctl("hw.model"),
            video: vec![cpu.clone()],
            cpu,
            memory: sysctl("hw.memsize").parse::<i64>().unwrap_or(0) / (1024 * 1024),
            screen: super::display::detect_local_display()
                .map(|d| format!("{}x{}", d.width, d.height))
                .unwrap_or_default(),
            ..Default::default()
        })
    }
}
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct WallpaperSource {
    pub path: PathBuf,
    pub modified: std::time::SystemTime,
    pub length: u64,
}
impl WallpaperSource {
    pub fn cached(&self) -> bool {
        false
    }
}
pub(crate) fn wallpaper_source() -> Result<WallpaperSource> {
    let mut path = [0; 4096];
    anyhow::ensure!(
        unsafe { fw_wallpaper_path(path.as_mut_ptr(), path.len()) },
        "無法取得主螢幕的桌布檔案"
    );
    let bytes = CStr::from_bytes_until_nul(&path)?.to_bytes();
    file_source(OsStr::from_bytes(bytes).into())
}

fn file_source(path: PathBuf) -> Result<WallpaperSource> {
    anyhow::ensure!(path.is_absolute(), "桌布必須是本機檔案");
    let metadata = std::fs::metadata(&path).context("無法讀取 Mac 桌布")?;
    anyhow::ensure!(
        metadata.is_file() && (1..=wallpaper::MAXIMUM_FILE).contains(&metadata.len()),
        "桌布檔案過大或無效"
    );
    Ok(WallpaperSource {
        path,
        modified: metadata.modified()?,
        length: metadata.len(),
    })
}

pub(crate) fn wallpaper_image(source: &WallpaperSource, logo: bool) -> Result<Vec<u8>> {
    let file = std::fs::File::open(&source.path)?;
    let metadata = file.metadata()?;
    anyhow::ensure!(
        metadata.is_file()
            && metadata.len() == source.length
            && metadata.modified()? == source.modified,
        "桌布已變更"
    );
    let mut bytes = Vec::new();
    file.take(wallpaper::MAXIMUM_FILE + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() as u64 == source.length, "讀取桌布時檔案已變更");
    render_card(&bytes, logo)
}

fn render_card(bytes: &[u8], logo: bool) -> Result<Vec<u8>> {
    const LIMIT: u32 = 1920;
    let mut pixels = vec![0; (LIMIT * LIMIT * 4) as usize];
    let (mut width, mut height) = (0, 0);
    // ImageIO writes at most LIMIT × LIMIT tightly packed RGBA pixels.
    anyhow::ensure!(
        unsafe {
            fw_wallpaper_pixels(
                bytes.as_ptr(),
                bytes.len(),
                pixels.as_mut_ptr(),
                LIMIT,
                &mut width,
                &mut height,
            )
        },
        "無法解碼 Mac 桌布"
    );
    pixels.truncate((width * height * 4) as usize);
    let image = image::RgbaImage::from_raw(width, height, pixels).context("桌布尺寸無效")?;
    wallpaper::compose(image.into(), logo)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_uses_the_display_name() {
        let output = std::process::Command::new("/usr/sbin/scutil")
            .args(["--get", "ComputerName"])
            .output()
            .unwrap();
        if output.status.success() {
            assert_eq!(
                computer_name().unwrap(),
                String::from_utf8(output.stdout).unwrap().trim()
            );
        }
    }

    #[test]
    fn mac_card_marks_only_the_upper_right() {
        let mut bytes = std::io::Cursor::new(Vec::new());
        let source = image::RgbImage::from_pixel(640, 360, image::Rgb([20, 30, 40]));
        source
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let decode = |logo| {
            image::load_from_memory(&render_card(bytes.get_ref(), logo).unwrap())
                .unwrap()
                .into_rgb8()
        };
        let (plain, marked) = (decode(false), decode(true));
        assert_eq!(marked.dimensions(), (640, 360));
        assert_eq!(plain.get_pixel(64, 90), marked.get_pixel(64, 90));
        assert!(
            marked
                .enumerate_pixels()
                .any(|(x, y, pixel)| x > 480 && y < 141 && plain.get_pixel(x, y) != pixel)
        );
        assert!(render_card(b"invalid", true).is_err());
    }
}
