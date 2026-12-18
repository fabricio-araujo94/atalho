//! Cached executable and shortcut icon extraction.

use atalho_core::Image;
use dashmap::DashMap;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

const ICON_CACHE_CAPACITY: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    path: PathBuf,
    modified: Option<SystemTime>,
}

#[derive(Default)]
struct IconCache {
    images: DashMap<CacheKey, Image>,
    lru: Mutex<VecDeque<CacheKey>>,
}

static ICON_CACHE: OnceLock<IconCache> = OnceLock::new();

fn cache() -> &'static IconCache {
    ICON_CACHE.get_or_init(IconCache::default)
}

/// Returns the cached or extracted icon for a file path.
///
/// Native extraction runs on Tokio's blocking thread pool. Missing files and
/// extraction failures return a generic application icon.
///
/// # Errors
/// Returns an error if the blocking task cannot be joined.
pub async fn icon_for(path: &Path) -> atalho_core::Result<Image> {
    let modified = tokio::fs::metadata(path)
        .await
        .ok()
        .and_then(|metadata| metadata.modified().ok());
    let key = CacheKey {
        path: path.to_path_buf(),
        modified,
    };
    if let Some(image) = cache().images.get(&key) {
        touch_lru(&key);
        return Ok(image.clone());
    }

    let path_buf = path.to_path_buf();
    let task_result = tokio::task::spawn_blocking(move || extract_icon(&path_buf))
        .await
        .map_err(|error| {
            atalho_core::AppError::platform_failed(format!("icon extraction task failed: {error}"))
        })?;
    #[cfg(windows)]
    let image = task_result.unwrap_or_else(|_| Image::generic());
    #[cfg(not(windows))]
    let image = task_result;
    insert_cache(key, image.clone());
    Ok(image)
}

fn touch_lru(key: &CacheKey) {
    if let Ok(mut lru) = cache().lru.lock() {
        if let Some(position) = lru.iter().position(|candidate| candidate == key) {
            let _ = lru.remove(position);
        }
        lru.push_back(key.clone());
    }
}

fn insert_cache(key: CacheKey, image: Image) {
    let Ok(mut lru) = cache().lru.lock() else {
        return;
    };
    if cache().images.insert(key.clone(), image).is_none() {
        lru.push_back(key);
    } else if let Some(position) = lru.iter().position(|candidate| candidate == &key) {
        let _ = lru.remove(position);
        lru.push_back(key);
    }
    while lru.len() > ICON_CACHE_CAPACITY {
        if let Some(expired) = lru.pop_front() {
            cache().images.remove(&expired);
        }
    }
}

#[cfg(any(windows, test))]
fn normalize_bgra_to_rgba(bgra: &mut [u8]) {
    let pixels = bgra.as_chunks_mut::<4>().0;
    let alpha_missing = pixels.iter().all(|pixel| pixel[3] == 0);

    for pixel in pixels {
        pixel.swap(0, 2);
        if alpha_missing {
            pixel[3] = 255;
        }
    }
}

#[cfg(any(windows, test))]
fn bitmap_buffer_layout(width: i32, height: i32) -> Option<(u32, u32, usize)> {
    if width == 0 || height == 0 {
        return None;
    }
    let width = u32::try_from(width).ok()?;
    let height = u32::try_from(height).ok()?;
    let byte_length = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?
        .checked_mul(4)?;
    if byte_length > usize::try_from(u32::MAX).ok()? {
        return None;
    }
    Some((width, height, byte_length))
}

#[cfg(windows)]
fn extract_icon(path: &Path) -> atalho_core::Result<Image> {
    windows_icon::extract(path).map_err(|error| {
        atalho_core::AppError::platform_failed(format!(
            "failed to extract icon from {}: {error}",
            path.display()
        ))
    })
}

#[cfg(not(windows))]
fn extract_icon(_path: &Path) -> Image {
    Image::generic()
}

#[cfg(windows)]
mod windows_icon {
    use super::{bitmap_buffer_layout, normalize_bgra_to_rgba};
    use atalho_core::Image;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
        DeleteObject, GetDC, GetDIBits, GetObjectW, HBITMAP, HDC, ReleaseDC,
    };
    use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::UI::Shell::{SHFILEINFOW, SHGFI_ICON, SHGFI_SMALLICON, SHGetFileInfoW};
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};
    use windows::core::{Error, HRESULT, PCWSTR};

    struct ComGuard;

    impl ComGuard {
        fn initialize() -> windows::core::Result<Self> {
            // SAFETY: COM is initialized on this blocking worker thread and balanced by Drop.
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
            Ok(Self)
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            // SAFETY: This guard is created only after successful COM initialization.
            unsafe { CoUninitialize() };
        }
    }

    struct OwnedIcon(HICON);

    impl Drop for OwnedIcon {
        fn drop(&mut self) {
            // SAFETY: This wrapper uniquely owns the icon returned by SHGetFileInfoW.
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }

    struct OwnedBitmap(HBITMAP);

    impl Drop for OwnedBitmap {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: GetIconInfo creates caller-owned bitmap handles.
                unsafe {
                    let _ = DeleteObject(self.0);
                }
            }
        }
    }

    struct ScreenDc(HDC);

    impl Drop for ScreenDc {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: Releases the valid screen DC acquired with GetDC(None).
                unsafe {
                    let _ = ReleaseDC(HWND::default(), self.0);
                }
            }
        }
    }

    struct MemoryDc(HDC);

    impl Drop for MemoryDc {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: Deletes the valid compatible DC created for icon rasterization.
                unsafe {
                    let _ = DeleteDC(self.0);
                }
            }
        }
    }

    pub fn extract(path: &Path) -> windows::core::Result<Image> {
        let _com = ComGuard::initialize()?;
        let path_wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut file_info = SHFILEINFOW::default();
        // SAFETY: path_wide is NUL-terminated and file_info points to writable storage.
        let result = unsafe {
            SHGetFileInfoW(
                PCWSTR(path_wide.as_ptr()),
                FILE_FLAGS_AND_ATTRIBUTES::default(),
                Some(&raw mut file_info),
                u32::try_from(size_of::<SHFILEINFOW>()).unwrap_or(u32::MAX),
                SHGFI_ICON | SHGFI_SMALLICON,
            )
        };
        if result == 0 || file_info.hIcon.is_invalid() {
            return Err(windows::core::Error::from_win32());
        }
        let icon = OwnedIcon(file_info.hIcon);
        let mut icon_info = ICONINFO::default();
        // SAFETY: icon_info is initialized writable storage; icon owns a valid HICON.
        unsafe { GetIconInfo(icon.0, &raw mut icon_info)? };
        let color_bitmap = OwnedBitmap(icon_info.hbmColor);
        let _mask_bitmap = OwnedBitmap(icon_info.hbmMask);
        if color_bitmap.0.is_invalid() {
            return Err(Error::new(
                HRESULT(0x80004005_u32 as i32),
                "icon has no color bitmap",
            ));
        }

        let mut bitmap = BITMAP::default();
        let expected_bitmap_size = i32::try_from(size_of::<BITMAP>()).unwrap_or(i32::MAX);
        // SAFETY: bitmap is writable storage for a BITMAP structure.
        let bitmap_size = unsafe {
            GetObjectW(
                color_bitmap.0,
                expected_bitmap_size,
                Some((&raw mut bitmap).cast()),
            )
        };
        if bitmap_size != expected_bitmap_size {
            return Err(Error::from_win32());
        }
        let Some((width, height, buffer_length)) =
            bitmap_buffer_layout(bitmap.bmWidth, bitmap.bmHeight)
        else {
            return Err(Error::new(
                HRESULT(0x80070057_u32 as i32),
                "invalid icon bitmap dimensions",
            ));
        };
        let image_size = u32::try_from(buffer_length)
            .map_err(|_| Error::new(HRESULT(0x80070057_u32 as i32), "icon bitmap is too large"))?;

        let screen_dc = ScreenDc(unsafe { GetDC(HWND::default()) });
        if screen_dc.0.is_invalid() {
            return Err(windows::core::Error::from_win32());
        }
        let memory_dc = MemoryDc(unsafe { CreateCompatibleDC(screen_dc.0) });
        if memory_dc.0.is_invalid() {
            return Err(windows::core::Error::from_win32());
        }

        let mut bitmap_info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(u32::MAX),
                biWidth: i32::try_from(width).unwrap_or(i32::MAX),
                biHeight: -i32::try_from(height).unwrap_or(i32::MAX),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: image_size,
                ..BITMAPINFOHEADER::default()
            },
            ..BITMAPINFO::default()
        };
        let mut bgra = Vec::new();
        bgra.try_reserve_exact(buffer_length).map_err(|error| {
            Error::new(
                HRESULT(0x8007000E_u32 as i32),
                format!("could not allocate icon bitmap buffer: {error}"),
            )
        })?;
        bgra.resize(buffer_length, 0);
        // SAFETY: The DIB buffer is large enough for the validated bitmap dimensions.
        let copied = unsafe {
            GetDIBits(
                memory_dc.0,
                color_bitmap.0,
                0,
                height,
                Some(bgra.as_mut_ptr().cast()),
                &raw mut bitmap_info,
                DIB_RGB_COLORS,
            )
        };
        if copied != i32::try_from(height).unwrap_or(i32::MAX) {
            return Err(windows::core::Error::from_win32());
        }
        normalize_bgra_to_rgba(&mut bgra);
        Ok(Image {
            width,
            height,
            rgba: bgra,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEST_CACHE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn test_path(label: &str) -> PathBuf {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

        std::env::temp_dir().join(format!(
            "atalho_icon_test_{}_{}_{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed),
            label
        ))
    }

    #[test]
    fn normalizing_bgra_preserves_transparent_pixels_when_alpha_is_present() {
        let mut pixels = [30, 20, 10, 0, 60, 50, 40, 128];

        normalize_bgra_to_rgba(&mut pixels);

        assert_eq!(pixels, [10, 20, 30, 0, 40, 50, 60, 128]);
    }

    #[test]
    fn bitmap_buffer_layout_uses_actual_dimensions() {
        assert_eq!(bitmap_buffer_layout(24, 32), Some((24, 32, 3_072)));
    }

    #[test]
    fn bitmap_buffer_layout_rejects_invalid_or_overflowing_dimensions() {
        assert_eq!(bitmap_buffer_layout(0, 16), None);
        assert_eq!(bitmap_buffer_layout(16, -1), None);
        assert_eq!(bitmap_buffer_layout(i32::MAX, i32::MAX), None);
    }

    #[test]
    fn normalizing_bgra_makes_bitmap_opaque_when_all_alpha_is_zero() {
        let mut pixels = [30, 20, 10, 0, 60, 50, 40, 0];

        normalize_bgra_to_rgba(&mut pixels);

        assert_eq!(pixels, [10, 20, 30, 255, 40, 50, 60, 255]);
    }

    #[tokio::test]
    async fn missing_icon_uses_generic_fallback() {
        let _guard = TEST_CACHE_LOCK.lock().await;
        let image = icon_for(&test_path("generic_fallback"))
            .await
            .expect("icon lookup should return a fallback");

        assert_eq!(image, Image::generic());
    }

    #[tokio::test]
    async fn icon_for_returns_cached_image() {
        let _guard = TEST_CACHE_LOCK.lock().await;
        let path = test_path("cache_hit");
        let key = CacheKey {
            path: path.clone(),
            modified: None,
        };
        let expected = Image {
            width: 1,
            height: 1,
            rgba: vec![1, 2, 3, 4],
        };
        insert_cache(key, expected.clone());

        let actual = icon_for(&path)
            .await
            .expect("cached icon lookup should succeed");

        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn icon_cache_evicts_least_recently_used_entry_over_capacity() {
        let _guard = TEST_CACHE_LOCK.lock().await;
        let keys: Vec<_> = (0..=ICON_CACHE_CAPACITY)
            .map(|index| CacheKey {
                path: test_path(&format!("lru_{index}")),
                modified: None,
            })
            .collect();

        for key in &keys[..ICON_CACHE_CAPACITY] {
            insert_cache(key.clone(), Image::generic());
        }
        touch_lru(&keys[0]);
        insert_cache(keys[ICON_CACHE_CAPACITY].clone(), Image::generic());

        assert!(cache().images.contains_key(&keys[0]));
        assert!(!cache().images.contains_key(&keys[1]));
        assert!(cache().images.contains_key(&keys[ICON_CACHE_CAPACITY]));
        assert_eq!(
            cache()
                .lru
                .lock()
                .expect("locking LRU should succeed")
                .len(),
            ICON_CACHE_CAPACITY
        );

        let mut lru = cache().lru.lock().expect("locking LRU should succeed");
        for key in &keys {
            cache().images.remove(key);
        }
        lru.retain(|key| !keys.contains(key));
    }
}
