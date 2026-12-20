//! Embedded recorder icons — the `imgListCmd` / `Icons.Load("main_*")`
//! assets, compiled into the binary.
//!
//! These used to be read at runtime from
//! `env!("CARGO_MANIFEST_DIR")/../../assets/recorder/Icons`, i.e. the
//! BUILD machine's source tree: a shipped binary on any other machine
//! silently rendered the command list, palette rail and context menu
//! without icons (same bug class as the launcher tray icon). The
//! reference embeds every one of these images in the assembly
//! (`imgListCmd.ImageStream`, `Icons.Load` resources), so embed the
//! PNG bytes here and decode from memory — no filesystem, no CWD.
//!
//! Only the icons the Rust code asks for by name live here
//! (`icon00`..=`icon35` for the command list, the `main_*` palette /
//! menu icons and their pre-scaled `_rail24` rail variants). Icons
//! referenced from `.slint` files (`@image-url(...)`: window/caption
//! icons, strip buttons, about/trial/welcome art, toolbar) are
//! already embedded by slint-build's generated `include_bytes!` and
//! are deliberately NOT duplicated here.

use std::cell::RefCell;
use std::collections::HashMap;

/// `(asset base name, PNG bytes)` for every name-addressable icon.
/// Total embedded size is ~46 KiB of PNG.
static EMBEDDED: &[(&str, &[u8])] = &[
    (
        "icon00",
        include_bytes!("../../../assets/recorder/Icons/icon00.png"),
    ),
    (
        "icon01",
        include_bytes!("../../../assets/recorder/Icons/icon01.png"),
    ),
    (
        "icon02",
        include_bytes!("../../../assets/recorder/Icons/icon02.png"),
    ),
    (
        "icon03",
        include_bytes!("../../../assets/recorder/Icons/icon03.png"),
    ),
    (
        "icon04",
        include_bytes!("../../../assets/recorder/Icons/icon04.png"),
    ),
    (
        "icon05",
        include_bytes!("../../../assets/recorder/Icons/icon05.png"),
    ),
    (
        "icon06",
        include_bytes!("../../../assets/recorder/Icons/icon06.png"),
    ),
    (
        "icon07",
        include_bytes!("../../../assets/recorder/Icons/icon07.png"),
    ),
    (
        "icon08",
        include_bytes!("../../../assets/recorder/Icons/icon08.png"),
    ),
    (
        "icon09",
        include_bytes!("../../../assets/recorder/Icons/icon09.png"),
    ),
    (
        "icon10",
        include_bytes!("../../../assets/recorder/Icons/icon10.png"),
    ),
    (
        "icon11",
        include_bytes!("../../../assets/recorder/Icons/icon11.png"),
    ),
    (
        "icon12",
        include_bytes!("../../../assets/recorder/Icons/icon12.png"),
    ),
    (
        "icon13",
        include_bytes!("../../../assets/recorder/Icons/icon13.png"),
    ),
    (
        "icon14",
        include_bytes!("../../../assets/recorder/Icons/icon14.png"),
    ),
    (
        "icon15",
        include_bytes!("../../../assets/recorder/Icons/icon15.png"),
    ),
    (
        "icon16",
        include_bytes!("../../../assets/recorder/Icons/icon16.png"),
    ),
    (
        "icon17",
        include_bytes!("../../../assets/recorder/Icons/icon17.png"),
    ),
    (
        "icon18",
        include_bytes!("../../../assets/recorder/Icons/icon18.png"),
    ),
    (
        "icon19",
        include_bytes!("../../../assets/recorder/Icons/icon19.png"),
    ),
    (
        "icon20",
        include_bytes!("../../../assets/recorder/Icons/icon20.png"),
    ),
    (
        "icon21",
        include_bytes!("../../../assets/recorder/Icons/icon21.png"),
    ),
    (
        "icon22",
        include_bytes!("../../../assets/recorder/Icons/icon22.png"),
    ),
    (
        "icon23",
        include_bytes!("../../../assets/recorder/Icons/icon23.png"),
    ),
    (
        "icon24",
        include_bytes!("../../../assets/recorder/Icons/icon24.png"),
    ),
    (
        "icon25",
        include_bytes!("../../../assets/recorder/Icons/icon25.png"),
    ),
    (
        "icon26",
        include_bytes!("../../../assets/recorder/Icons/icon26.png"),
    ),
    (
        "icon27",
        include_bytes!("../../../assets/recorder/Icons/icon27.png"),
    ),
    (
        "icon28",
        include_bytes!("../../../assets/recorder/Icons/icon28.png"),
    ),
    (
        "icon29",
        include_bytes!("../../../assets/recorder/Icons/icon29.png"),
    ),
    (
        "icon30",
        include_bytes!("../../../assets/recorder/Icons/icon30.png"),
    ),
    (
        "icon31",
        include_bytes!("../../../assets/recorder/Icons/icon31.png"),
    ),
    (
        "icon32",
        include_bytes!("../../../assets/recorder/Icons/icon32.png"),
    ),
    (
        "icon33",
        include_bytes!("../../../assets/recorder/Icons/icon33.png"),
    ),
    (
        "icon34",
        include_bytes!("../../../assets/recorder/Icons/icon34.png"),
    ),
    (
        "icon35",
        include_bytes!("../../../assets/recorder/Icons/icon35.png"),
    ),
    (
        "main_clipboardToolStripDropDownButton2",
        include_bytes!("../../../assets/recorder/Icons/main_clipboardToolStripDropDownButton2.png"),
    ),
    (
        "main_commantToolStripButton4",
        include_bytes!("../../../assets/recorder/Icons/main_commantToolStripButton4.png"),
    ),
    (
        "main_copyToolStripMenuItem1",
        include_bytes!("../../../assets/recorder/Icons/main_copyToolStripMenuItem1.png"),
    ),
    (
        "main_cutToolStripMenuItem1",
        include_bytes!("../../../assets/recorder/Icons/main_cutToolStripMenuItem1.png"),
    ),
    (
        "main_delayToolStripDropDownButton2",
        include_bytes!("../../../assets/recorder/Icons/main_delayToolStripDropDownButton2.png"),
    ),
    (
        "main_fileToolStripDropDownButton2",
        include_bytes!("../../../assets/recorder/Icons/main_fileToolStripDropDownButton2.png"),
    ),
    (
        "main_findImageToolStripButton",
        include_bytes!("../../../assets/recorder/Icons/main_findImageToolStripButton.png"),
    ),
    (
        "main_gotoToolStripButton3",
        include_bytes!("../../../assets/recorder/Icons/main_gotoToolStripButton3.png"),
    ),
    (
        "main_ifToolStripDropDownButton2",
        include_bytes!("../../../assets/recorder/Icons/main_ifToolStripDropDownButton2.png"),
    ),
    (
        "main_importMacroToolStripButton5",
        include_bytes!("../../../assets/recorder/Icons/main_importMacroToolStripButton5.png"),
    ),
    (
        "main_labelToolStripButton1",
        include_bytes!("../../../assets/recorder/Icons/main_labelToolStripButton1.png"),
    ),
    (
        "main_messageBoxToolStripButton4",
        include_bytes!("../../../assets/recorder/Icons/main_messageBoxToolStripButton4.png"),
    ),
    (
        "main_moveDownToolStripMenuItem1",
        include_bytes!("../../../assets/recorder/Icons/main_moveDownToolStripMenuItem1.png"),
    ),
    (
        "main_moveUpToolStripMenuItem1",
        include_bytes!("../../../assets/recorder/Icons/main_moveUpToolStripMenuItem1.png"),
    ),
    (
        "main_openWebsiteToolStripButton5",
        include_bytes!("../../../assets/recorder/Icons/main_openWebsiteToolStripButton5.png"),
    ),
    (
        "main_pasteToolStripMenuItem1",
        include_bytes!("../../../assets/recorder/Icons/main_pasteToolStripMenuItem1.png"),
    ),
    (
        "main_pauseBreakToolStripDropDownButton2",
        include_bytes!(
            "../../../assets/recorder/Icons/main_pauseBreakToolStripDropDownButton2.png"
        ),
    ),
    (
        "main_pixelCommandsToolStripButton1",
        include_bytes!("../../../assets/recorder/Icons/main_pixelCommandsToolStripButton1.png"),
    ),
    (
        "main_rasToolStripButton3",
        include_bytes!("../../../assets/recorder/Icons/main_rasToolStripButton3.png"),
    ),
    (
        "main_repeatToolStripDropDownButton3",
        include_bytes!("../../../assets/recorder/Icons/main_repeatToolStripDropDownButton3.png"),
    ),
    (
        "main_runCSharpToolStripButton",
        include_bytes!("../../../assets/recorder/Icons/main_runCSharpToolStripButton.png"),
    ),
    (
        "main_shutdownToolStripButton2",
        include_bytes!("../../../assets/recorder/Icons/main_shutdownToolStripButton2.png"),
    ),
    (
        "main_toolStripButton6",
        include_bytes!("../../../assets/recorder/Icons/main_toolStripButton6.png"),
    ),
    (
        "main_toolStripButton7",
        include_bytes!("../../../assets/recorder/Icons/main_toolStripButton7.png"),
    ),
    (
        "main_toolStripButton9",
        include_bytes!("../../../assets/recorder/Icons/main_toolStripButton9.png"),
    ),
    (
        "main_typeTextToolStripDropDownButton2",
        include_bytes!("../../../assets/recorder/Icons/main_typeTextToolStripDropDownButton2.png"),
    ),
    (
        "main_windowTtoolStripDropDownButton2",
        include_bytes!("../../../assets/recorder/Icons/main_windowTtoolStripDropDownButton2.png"),
    ),
    (
        "main_clipboardToolStripDropDownButton2_rail24",
        include_bytes!(
            "../../../assets/recorder/Icons/main_clipboardToolStripDropDownButton2_rail24.png"
        ),
    ),
    (
        "main_commantToolStripButton4_rail24",
        include_bytes!("../../../assets/recorder/Icons/main_commantToolStripButton4_rail24.png"),
    ),
    (
        "main_delayToolStripDropDownButton2_rail24",
        include_bytes!(
            "../../../assets/recorder/Icons/main_delayToolStripDropDownButton2_rail24.png"
        ),
    ),
    (
        "main_fileToolStripDropDownButton2_rail24",
        include_bytes!(
            "../../../assets/recorder/Icons/main_fileToolStripDropDownButton2_rail24.png"
        ),
    ),
    (
        "main_findImageToolStripButton_rail24",
        include_bytes!("../../../assets/recorder/Icons/main_findImageToolStripButton_rail24.png"),
    ),
    (
        "main_gotoToolStripButton3_rail24",
        include_bytes!("../../../assets/recorder/Icons/main_gotoToolStripButton3_rail24.png"),
    ),
    (
        "main_ifToolStripDropDownButton2_rail24",
        include_bytes!("../../../assets/recorder/Icons/main_ifToolStripDropDownButton2_rail24.png"),
    ),
    (
        "main_importMacroToolStripButton5_rail24",
        include_bytes!(
            "../../../assets/recorder/Icons/main_importMacroToolStripButton5_rail24.png"
        ),
    ),
    (
        "main_labelToolStripButton1_rail24",
        include_bytes!("../../../assets/recorder/Icons/main_labelToolStripButton1_rail24.png"),
    ),
    (
        "main_messageBoxToolStripButton4_rail24",
        include_bytes!("../../../assets/recorder/Icons/main_messageBoxToolStripButton4_rail24.png"),
    ),
    (
        "main_openWebsiteToolStripButton5_rail24",
        include_bytes!(
            "../../../assets/recorder/Icons/main_openWebsiteToolStripButton5_rail24.png"
        ),
    ),
    (
        "main_pauseBreakToolStripDropDownButton2_rail24",
        include_bytes!(
            "../../../assets/recorder/Icons/main_pauseBreakToolStripDropDownButton2_rail24.png"
        ),
    ),
    (
        "main_pixelCommandsToolStripButton1_rail24",
        include_bytes!(
            "../../../assets/recorder/Icons/main_pixelCommandsToolStripButton1_rail24.png"
        ),
    ),
    (
        "main_rasToolStripButton3_rail24",
        include_bytes!("../../../assets/recorder/Icons/main_rasToolStripButton3_rail24.png"),
    ),
    (
        "main_repeatToolStripDropDownButton3_rail24",
        include_bytes!(
            "../../../assets/recorder/Icons/main_repeatToolStripDropDownButton3_rail24.png"
        ),
    ),
    (
        "main_runCSharpToolStripButton_rail24",
        include_bytes!("../../../assets/recorder/Icons/main_runCSharpToolStripButton_rail24.png"),
    ),
    (
        "main_shutdownToolStripButton2_rail24",
        include_bytes!("../../../assets/recorder/Icons/main_shutdownToolStripButton2_rail24.png"),
    ),
    (
        "main_toolStripButton6_rail24",
        include_bytes!("../../../assets/recorder/Icons/main_toolStripButton6_rail24.png"),
    ),
    (
        "main_toolStripButton7_rail24",
        include_bytes!("../../../assets/recorder/Icons/main_toolStripButton7_rail24.png"),
    ),
    (
        "main_toolStripButton9_rail24",
        include_bytes!("../../../assets/recorder/Icons/main_toolStripButton9_rail24.png"),
    ),
    (
        "main_typeTextToolStripDropDownButton2_rail24",
        include_bytes!(
            "../../../assets/recorder/Icons/main_typeTextToolStripDropDownButton2_rail24.png"
        ),
    ),
    (
        "main_windowTtoolStripDropDownButton2_rail24",
        include_bytes!(
            "../../../assets/recorder/Icons/main_windowTtoolStripDropDownButton2_rail24.png"
        ),
    ),
];

/// PNG bytes for an embedded icon base name (`icon28`,
/// `main_cutToolStripMenuItem1`, `..._rail24`), or `None` when the
/// name is not a bundled asset.
pub fn embedded_icon_bytes(name: &str) -> Option<&'static [u8]> {
    EMBEDDED
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, bytes)| *bytes)
}

thread_local! {
    /// Decoded icons by name — the `ImageList` equivalent: each asset
    /// decodes at most once per thread and every caller shares the
    /// same `slint::Image` buffer.
    static ICON_CACHE: RefCell<HashMap<String, slint::Image>> = RefCell::new(HashMap::new());
}

fn decode_png(bytes: &[u8]) -> slint::Image {
    let Ok(img) = image::load_from_memory(bytes) else {
        return slint::Image::default();
    };
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), w, h);
    slint::Image::from_rgba8(buf)
}

/// Decoded embedded icon by base name. Unknown names yield the empty
/// image (the specified `ImgIndex == -1` / missing-resource path)
/// instead of touching the filesystem or panicking.
pub fn icon_image(name: &str) -> slint::Image {
    // Only bundled names enter the cache. Caching misses too would
    // retain a copy of every distinct unknown name for the life of
    // the thread, so repeated lookups of arbitrary (e.g. mistyped or
    // oversized) names grew memory without bound; a miss is cheap
    // to recompute and yields the same empty image either way.
    let Some(bytes) = embedded_icon_bytes(name) else {
        return slint::Image::default();
    };
    ICON_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(img) = cache.get(name) {
            return img.clone();
        }
        let img = decode_png(bytes);
        cache.insert(name.to_string(), img.clone());
        img
    })
}

/// Palette-rail icon: prefers the pre-scaled `<name>_rail24` asset
/// (24x24, GDI+-matched resample of the 16x16 source) when one is
/// bundled. The reference pipeline is source16 -> GDI+ upscale to
/// ImageScalingSize=24 -> display at ~18-20px, so the 24px asset
/// downscaled by Slint tracks it closest. Menus/toolbar/command list
/// keep using [`icon_image`] directly.
pub fn rail_icon_image(name: &str) -> slint::Image {
    let rail = format!("{name}_rail24");
    if embedded_icon_bytes(&rail).is_some() {
        icon_image(&rail)
    } else {
        icon_image(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_embedded_icon_decodes_without_filesystem() {
        // Regression guard for the build-machine-path bug: every
        // bundled icon must decode from its embedded bytes alone,
        // with a real size and no source path attached.
        assert!(EMBEDDED.len() >= 36 + 27);
        for (name, bytes) in EMBEDDED {
            assert!(!bytes.is_empty(), "{name} embedded empty");
            assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "{name} is a PNG");
            let img = icon_image(name);
            assert!(img.size().width > 0, "{name} decoded to empty image");
            assert!(img.path().is_none(), "{name} must not carry a file path");
        }
    }

    #[test]
    fn command_and_rail_icons_have_expected_sizes() {
        for idx in 0..36 {
            let img = icon_image(&format!("icon{idx:02}"));
            assert_eq!(img.size().width, 16, "icon{idx:02} width");
            assert_eq!(img.size().height, 16, "icon{idx:02} height");
        }
        // Rail variant is the 24px pre-scale; menu-only icons without
        // one fall back to the 16px base asset.
        assert_eq!(
            rail_icon_image("main_delayToolStripDropDownButton2")
                .size()
                .width,
            24
        );
        assert_eq!(
            rail_icon_image("main_cutToolStripMenuItem1").size().width,
            16
        );
    }

    #[test]
    fn unknown_icon_is_empty_not_a_filesystem_probe() {
        assert!(embedded_icon_bytes("no_such_icon").is_none());
        let img = icon_image("no_such_icon");
        assert_eq!(img.size().width, 0);
        assert!(img.path().is_none());
    }

    #[test]
    fn unknown_icons_are_not_cached() {
        // Misses must not be retained: the cache is keyed by caller
        // supplied names, so caching them would keep a copy of every
        // distinct unknown name (however long) for the thread's life.
        let cached = || ICON_CACHE.with(|c| c.borrow().len());
        let before = cached();
        for name in ["no_such_icon", "icon36", "icon00.png", "ICON00", ""] {
            assert_eq!(icon_image(name).size().width, 0, "{name:?}");
            assert_eq!(rail_icon_image(name).size().width, 0, "rail {name:?}");
        }
        let huge = "x".repeat(1 << 20);
        assert_eq!(icon_image(&huge).size().width, 0);
        assert_eq!(cached(), before, "unknown names polluted the cache");

        // A bundled icon still decodes once and is then served from
        // the cache without growing it further.
        assert_eq!(icon_image("icon00").size().width, 16);
        assert_eq!(cached(), before + 1);
        assert_eq!(icon_image("icon00").size().width, 16);
        assert_eq!(cached(), before + 1);
    }

    #[test]
    fn embedded_names_are_unique() {
        // Lookup returns the first match, so a duplicated name would
        // silently shadow the later asset.
        let mut names: Vec<&str> = EMBEDDED.iter().map(|(n, _)| *n).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), EMBEDDED.len());
    }
}
