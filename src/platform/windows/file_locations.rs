//! User-owned file browser roots. Called only by the ordinary-user file worker.
use std::path::PathBuf;
use windows::Win32::{System::Com::CoTaskMemFree, UI::Shell::*};

pub(crate) fn known_folders() -> Vec<(PathBuf, &'static str, &'static str)> {
    [
        (FOLDERID_Documents, "文件", "document"),
        (FOLDERID_Desktop, "桌面", "desktop"),
        (FOLDERID_Pictures, "圖片", "picture"),
        (FOLDERID_Videos, "視訊", "video"),
        (FOLDERID_Music, "音樂", "music"),
        (FOLDERID_Downloads, "下載", "download"),
    ]
    .into_iter()
    .filter_map(|(id, name, icon)| unsafe {
        // Resolve redirected/OneDrive folders, never synthesize UserProfile suffixes.
        // DONT_VERIFY avoids contacting an unavailable network redirection here;
        // the file backend only exposes existing local directories.
        let raw = SHGetKnownFolderPath(&id, KF_FLAG_DONT_VERIFY, None).ok()?;
        let path = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        let path = PathBuf::from(path.ok()?);
        let text = path.to_str()?;
        (text.as_bytes().get(1) == Some(&b':') && path.is_dir()).then_some((path, name, icon))
    })
    .collect()
}
