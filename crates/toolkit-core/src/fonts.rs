use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use typst::foundations::Bytes;
use typst::text::{Font, FontBook, FontInfo};
use typst::utils::LazyHash;

const MAX_SYSTEM_FONT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FONT_SCAN_DEPTH: usize = 8;

/// Cross-platform font resolution boundary used by the offline Typst PDF engine.
///
/// Resolution order is:
/// 1. Document-embedded fonts (when provided via [`DefaultFontProvider::with_embedded_fonts`])
/// 2. Bundled permissive open-source fonts (identical on Windows and Android offline)
/// 3. Optional non-fatal OS system font discovery for extended CJK/regional scripts
pub trait FontProvider: Send + Sync {
    fn book(&self) -> &LazyHash<FontBook>;
    fn font(&self, index: usize) -> Option<Font>;
}

enum FontSlot {
    Bundled(Font),
    System {
        path: PathBuf,
        face_index: u32,
        loaded: OnceLock<Option<Font>>,
    },
}

impl FontSlot {
    fn get(&self) -> Option<Font> {
        match self {
            FontSlot::Bundled(font) => Some(font.clone()),
            FontSlot::System {
                path,
                face_index,
                loaded,
            } => loaded
                .get_or_init(|| {
                    let bytes = read_font_file(path)?;
                    Font::new(Bytes::new(bytes), *face_index)
                })
                .clone(),
        }
    }
}

struct FontCatalog {
    book: LazyHash<FontBook>,
    infos: Vec<FontInfo>,
    slots: Vec<FontSlot>,
}

impl FontCatalog {
    fn bundled_only() -> Self {
        let mut book = FontBook::new();
        let mut infos = Vec::new();
        let mut slots = Vec::new();

        for slice in bundled_font_slices() {
            for font in Font::iter(Bytes::new(slice)) {
                let info = font.info().clone();
                book.push(info.clone());
                infos.push(info);
                slots.push(FontSlot::Bundled(font));
            }
        }

        Self {
            book: LazyHash::new(book),
            infos,
            slots,
        }
    }

    fn bundled_with_system() -> Self {
        let mut catalog = Self::bundled_only();
        let mut book = FontBook::from_infos(catalog.infos.iter().cloned());

        for root in system_font_dirs() {
            if root.is_dir() {
                scan_font_dir(&root, 0, &mut book, &mut catalog.infos, &mut catalog.slots);
            }
        }

        catalog.book = LazyHash::new(book);
        catalog
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.slots.get(index).and_then(FontSlot::get)
    }
}

static BUNDLED_CATALOG: OnceLock<Arc<FontCatalog>> = OnceLock::new();
static GLOBAL_CATALOG: OnceLock<Arc<FontCatalog>> = OnceLock::new();

/// Default cross-platform font provider backed by bundled OFL/GUST/Vera fonts
/// and optional lazy OS font fallback scanning via pure `std::fs`.
#[derive(Clone)]
pub struct DefaultFontProvider {
    base: Arc<FontCatalog>,
    embedded_fonts: Arc<Vec<Font>>,
    book_override: Option<Arc<LazyHash<FontBook>>>,
}

impl DefaultFontProvider {
    /// Returns a shared provider containing bundled fonts followed by lazily
    /// loaded OS system fonts for extended CJK and regional Unicode coverage.
    pub fn global() -> Self {
        let base = GLOBAL_CATALOG
            .get_or_init(|| Arc::new(FontCatalog::bundled_with_system()))
            .clone();
        Self {
            base,
            embedded_fonts: Arc::new(Vec::new()),
            book_override: None,
        }
    }

    /// Returns a shared provider containing only the bundled fonts with zero
    /// filesystem access. Guarantees identical output on Windows and Android.
    pub fn bundled_only() -> Self {
        let base = BUNDLED_CATALOG
            .get_or_init(|| Arc::new(FontCatalog::bundled_only()))
            .clone();
        Self {
            base,
            embedded_fonts: Arc::new(Vec::new()),
            book_override: None,
        }
    }

    /// Builds a provider that prioritizes document-embedded font blobs ahead
    /// of the bundled and optional system font fallbacks.
    pub fn with_embedded_fonts(extra_font_blobs: &[Vec<u8>]) -> Self {
        let base = GLOBAL_CATALOG
            .get_or_init(|| Arc::new(FontCatalog::bundled_with_system()))
            .clone();
        if extra_font_blobs.is_empty() {
            return Self {
                base,
                embedded_fonts: Arc::new(Vec::new()),
                book_override: None,
            };
        }

        let mut embedded_fonts = Vec::new();
        let mut book = FontBook::new();
        for blob in extra_font_blobs {
            if blob.is_empty() || blob.len() as u64 > MAX_SYSTEM_FONT_BYTES {
                continue;
            }
            let bytes = Bytes::new(blob.clone());
            for font in Font::iter(bytes) {
                book.push(font.info().clone());
                embedded_fonts.push(font);
            }
        }

        if embedded_fonts.is_empty() {
            return Self {
                base,
                embedded_fonts: Arc::new(Vec::new()),
                book_override: None,
            };
        }

        for info in &base.infos {
            book.push(info.clone());
        }

        Self {
            base,
            embedded_fonts: Arc::new(embedded_fonts),
            book_override: Some(Arc::new(LazyHash::new(book))),
        }
    }

    /// Total number of registered font faces available to Typst.
    pub fn face_count(&self) -> usize {
        self.embedded_fonts.len() + self.base.slots.len()
    }
}

impl Default for DefaultFontProvider {
    fn default() -> Self {
        Self::global()
    }
}

impl FontProvider for DefaultFontProvider {
    fn book(&self) -> &LazyHash<FontBook> {
        match &self.book_override {
            Some(book) => book.as_ref(),
            None => &self.base.book,
        }
    }

    fn font(&self, index: usize) -> Option<Font> {
        if let Some(font) = self.embedded_fonts.get(index) {
            return Some(font.clone());
        }
        let adjusted = index.checked_sub(self.embedded_fonts.len())?;
        self.base.font(adjusted)
    }
}

/// Returns the static font byte slices bundled into `toolkit-core`:
/// - Noto Sans (Regular, Bold, Italic, Bold Italic) — SIL OFL 1.1
/// - Libertinus Serif — SIL OFL 1.1
/// - New Computer Modern & New Computer Modern Math — GUST Font License
/// - DejaVu Sans Mono — Bitstream Vera / Public Domain
pub(crate) fn bundled_font_slices() -> Vec<&'static [u8]> {
    let mut slices = vec![
        notosans::REGULAR_TTF,
        notosans::BOLD_TTF,
        notosans::ITALIC_TTF,
        notosans::BOLD_ITALIC_TTF,
    ];
    slices.extend(typst_assets::fonts());
    slices
}

pub(crate) fn system_font_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    #[cfg(target_os = "windows")]
    {
        if let Some(root) = std::env::var_os("SystemRoot") {
            dirs.push(PathBuf::from(root).join("Fonts"));
        } else {
            dirs.push(PathBuf::from(r"C:\Windows\Fonts"));
        }
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(
                PathBuf::from(local_app_data)
                    .join("Microsoft")
                    .join("Windows")
                    .join("Fonts"),
            );
        }
    }

    #[cfg(target_os = "android")]
    {
        dirs.push(PathBuf::from("/system/fonts"));
        dirs.push(PathBuf::from("/product/fonts"));
        dirs.push(PathBuf::from("/system_ext/fonts"));
    }

    #[cfg(all(unix, not(target_os = "android")))]
    {
        dirs.push(PathBuf::from("/System/Library/Fonts"));
        dirs.push(PathBuf::from("/Library/Fonts"));
        dirs.push(PathBuf::from("/usr/share/fonts"));
        dirs.push(PathBuf::from("/usr/local/share/fonts"));
    }

    dirs
}

fn scan_font_dir(
    dir: &Path,
    depth: usize,
    book: &mut FontBook,
    infos: &mut Vec<FontInfo>,
    slots: &mut Vec<FontSlot>,
) {
    if depth > MAX_FONT_SCAN_DEPTH {
        return;
    }

    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    let mut paths: Vec<PathBuf> = entries.filter_map(|entry| entry.ok().map(|e| e.path())).collect();
    paths.sort();

    for path in paths {
        if path.is_dir() {
            scan_font_dir(&path, depth + 1, book, infos, slots);
            continue;
        }
        if !is_supported_font_file(&path) {
            continue;
        }
        let Some(bytes) = read_font_file(&path) else {
            continue;
        };

        let mut face_index = 0u32;
        for info in FontInfo::iter(&bytes) {
            book.push(info.clone());
            infos.push(info);
            slots.push(FontSlot::System {
                path: path.clone(),
                face_index,
                loaded: OnceLock::new(),
            });
            face_index = face_index.saturating_add(1);
        }
    }
}

fn is_supported_font_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "ttf" | "otf" | "ttc" | "otc"
    )
}

fn read_font_file(path: &Path) -> Option<Vec<u8>> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_SYSTEM_FONT_BYTES {
        return None;
    }

    let mut file = File::open(path).ok()?;
    let mut buf = Vec::with_capacity(meta.len().min(4 * 1024 * 1024) as usize);
    (&mut file)
        .take(MAX_SYSTEM_FONT_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > MAX_SYSTEM_FONT_BYTES {
        return None;
    }
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_provider_loads_sans_serif_mono_and_math_without_system_fonts() {
        let provider = DefaultFontProvider::bundled_only();
        assert!(provider.face_count() >= 15);
        assert!(provider.book().contains_family("noto sans"));
        assert!(provider.book().contains_family("libertinus serif"));
        assert!(provider.book().contains_family("new computer modern"));
        assert!(provider.book().contains_family("new computer modern math"));
        assert!(provider.book().contains_family("dejavu sans mono"));
        assert!(provider.font(0).is_some());
        assert!(provider.font(usize::MAX).is_none());
    }
}
