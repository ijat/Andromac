//! The fonts the toolkit needs: it bundles none, so the app embeds RznSans (Regular, Medium) and the
//! mono face. The directory is `ANDROMAC_FONT_DIR`, set by the gitignored `.cargo/config.toml`
//!.

use lune_ui::text::TextCache;

const UI_FONT: &str = "RznSans";
const MONO_FONT: &str = "RobotoMono Nerd Font Mono";

/// The shaped-text cache with the three fonts loaded, in the starter's order.
pub fn text_cache() -> TextCache {
    TextCache::new_static(
        &[
            include_bytes!(concat!(
                env!("ANDROMAC_FONT_DIR"),
                "/RobotoMonoNerdFontMono-Regular.ttf"
            ))
            .as_slice(),
            include_bytes!(concat!(env!("ANDROMAC_FONT_DIR"), "/RznSans-Regular.ttf")),
            include_bytes!(concat!(env!("ANDROMAC_FONT_DIR"), "/RznSans-Medium.ttf")),
        ],
        UI_FONT,
        MONO_FONT,
    )
}
