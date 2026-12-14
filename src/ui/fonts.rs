//! The complete egui fonts, compressed at build time and shared by all windows.
use egui::{FontData, FontDefinitions, FontFamily, FontTweak};
use std::{
    io::Read,
    path::PathBuf,
    sync::{Arc, LazyLock},
};

pub(crate) fn definitions() -> FontDefinitions {
    static FONTS: LazyLock<FontDefinitions> = LazyLock::new(|| {
        let mut fonts = FontDefinitions::empty();
        // Keep egui 0.36.1's exact font set, fallback order and emoji metrics.
        // Font sources and licenses come from epaint_default_fonts of that version.
        macro_rules! font {
            ($name:literal, $scale:expr) => {{
                let mut bytes = Vec::new();
                flate2::read::ZlibDecoder::new(
                    include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".zlib")).as_slice(),
                )
                .read_to_end(&mut bytes)
                .expect("invalid bundled font");
                fonts.font_data.insert(
                    $name.into(),
                    Arc::new(FontData::from_owned(bytes).tweak(FontTweak {
                        scale: $scale,
                        ..Default::default()
                    })),
                );
            }};
        }
        font!("Hack", 1.0);
        font!("Ubuntu-Light", 1.0);
        font!("NotoEmoji-Regular", 0.81);
        font!("emoji-icon-font", 0.90);
        fonts.families.insert(
            FontFamily::Monospace,
            [
                "Hack",
                "Ubuntu-Light",
                "NotoEmoji-Regular",
                "emoji-icon-font",
            ]
            .map(String::from)
            .into(),
        );
        fonts.families.insert(
            FontFamily::Proportional,
            ["Ubuntu-Light", "NotoEmoji-Regular", "emoji-icon-font"]
                .map(String::from)
                .into(),
        );
        add_system_cjk(&mut fonts);
        fonts
    });
    FONTS.clone()
}

/// Where the system keeps a font that covers Chinese, best first.
fn system_cjk_candidates() -> Vec<(PathBuf, u32)> {
    #[cfg(windows)]
    {
        let directory = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join("Fonts");
        ["msyh.ttc", "msyhbd.ttc", "simhei.ttf", "simsun.ttc"]
            .into_iter()
            .map(|name| (directory.join(name), 0))
            .collect()
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn fw_cjk_font(path: *mut std::ffi::c_char, capacity: usize, index: *mut u32) -> bool;
        }
        // Use PingFang SC Regular for both scripts. The first face in PingFang.ttc
        // on some systems lacks common simplified characters such as 远 and 迟.
        let mut bytes = [0u8; 4096];
        let mut index = 0;
        let mut candidates = Vec::new();
        if unsafe { fw_cjk_font(bytes.as_mut_ptr().cast(), bytes.len(), &mut index) }
            && let Ok(path) = std::ffi::CStr::from_bytes_until_nul(&bytes)
        {
            use std::os::unix::ffi::OsStrExt;
            candidates.push((
                PathBuf::from(std::ffi::OsStr::from_bytes(path.to_bytes())),
                index,
            ));
        }
        candidates.push((PathBuf::from("/System/Library/Fonts/STHeiti Light.ttc"), 0));
        candidates
    }
    // Distributions place CJK fonts under a few well-known names; fontconfig
    // is not linked in, so the list is walked directly.
    #[cfg(target_os = "linux")]
    {
        [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/opentype/noto/NotoSerifCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/opentype/source-han-sans/SourceHanSans-Regular.otf",
            "/usr/share/fonts/truetype/arphic/uming.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
            "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
        ]
        .into_iter()
        .map(|name| (PathBuf::from(name), 0))
        .collect()
    }
}

fn add_system_cjk(fonts: &mut FontDefinitions) {
    let system = system_cjk_candidates()
        .into_iter()
        .find_map(|(path, index)| std::fs::read(&path).ok().map(|bytes| (path, index, bytes)));
    if let Some((path, index, bytes)) = system {
        let name = "system-cjk".to_owned();
        let mut data = FontData::from_owned(bytes);
        data.index = index;
        fonts.font_data.insert(name.clone(), Arc::new(data));
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            fonts.families.entry(family).or_default().push(name.clone());
        }
        tracing::debug!(path = %path.display(), index, "installed system CJK font");
    } else {
        tracing::warn!("no system CJK font found; non-Latin labels may be unavailable");
    }
}

pub(crate) fn install(ctx: &egui::Context) {
    ctx.set_fonts(definitions());
    ctx.request_repaint();
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn mac_fonts_cover_remote_controls_in_both_scripts() {
    let mut fonts = egui::epaint::text::Fonts::new(Default::default(), definitions());
    for id in [
        egui::FontId::proportional(16.0),
        egui::FontId::monospace(16.0),
    ] {
        for c in "远程访问通知遠端存取通知稳定性延迟查杀复杂考虑鉴权".chars()
        {
            assert!(fonts.has_glyph(&id, c), "missing {c} in {:?}", id.family);
        }
    }
}
