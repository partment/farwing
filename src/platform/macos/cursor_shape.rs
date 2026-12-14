/// A pointer shape as the host reports it: PNG, base64-encoded.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Image {
    pub width: u32,
    pub height: u32,
    pub hotspot: [u32; 2],
    pub kind: i32,
    pub png: String,
}
/// Where the pointer is and what it looks like, sampled with each frame.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Snapshot {
    pub showing: bool,
    pub position: Option<(i32, i32)>,
    pub image: Option<Image>,
}

static ARROWS: std::sync::OnceLock<[Image; 2]> = std::sync::OnceLock::new();

pub(crate) fn prepare() {
    ARROWS.get_or_init(|| [1, 2].map(arrow));
}

fn arrow(scale: u32) -> Image {
    use base64::Engine as _;
    unsafe extern "C" {
        fn fw_arrow(
            scale: u32,
            width: *mut u32,
            height: *mut u32,
            hotspot: *mut u32,
        ) -> *mut std::ffi::c_void;
    }
    let (mut width, mut height, mut hotspot) = (0, 0, [0; 2]);
    let png = unsafe {
        super::videotoolbox::take_data(fw_arrow(
            scale,
            &mut width,
            &mut height,
            hotspot.as_mut_ptr(),
        ))
    };
    if let Some(png) = png
        && hotspot[0] < width
        && hotspot[1] < height
    {
        return Image {
            width,
            height,
            hotspot,
            // A custom bitmap keeps Windows on a single cursor path. An ID
            // without pixels alternates the native arrow and a scaled copy.
            kind: 0,
            png: base64::engine::general_purpose::STANDARD.encode(png),
        };
    }
    fallback(scale)
}

fn fallback(scale: u32) -> Image {
    Image {
        width: 32 * scale,
        height: 32 * scale,
        hotspot: [0, 0],
        kind: 32512,
        png: String::new(),
    }
}

impl Snapshot {
    pub(super) fn desktop(position: Option<(i32, i32)>, dpi: Option<u32>) -> Self {
        let index = usize::from(dpi.unwrap_or(100) >= 150);
        let image = ARROWS.get().map_or_else(
            || fallback(index as u32 + 1),
            |images| images[index].clone(),
        );
        Self {
            showing: true,
            position,
            image: Some(image),
        }
    }
}

#[test]
fn retina_arrow_stays_the_same_when_the_pointer_moves() {
    let sample = |p, scale| Snapshot::desktop(p, Some(scale)).image.unwrap();
    let normal = sample(None, 100);
    let retina = sample(Some((0, 0)), 200);
    for position in [None, Some((120, 800)), Some((3838, 2158))] {
        assert_eq!(sample(position, 200), retina);
    }
    assert_eq!(
        (retina.width, retina.height),
        (normal.width * 2, normal.height * 2)
    );
    assert_eq!(retina.hotspot, normal.hotspot.map(|c| c * 2));
}
