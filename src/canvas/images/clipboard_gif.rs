use std::path::PathBuf;

#[cfg(any(target_os = "macos", target_os = "windows"))]
use super::gif::MAX_GIF_BYTES;

#[cfg(target_os = "macos")]
pub(super) fn read_data() -> Option<Vec<u8>> {
    use objc2_app_kit::NSPasteboard;
    use objc2_foundation::NSString;

    let pasteboard = NSPasteboard::generalPasteboard();
    ["com.compuserve.gif", "image/gif"]
        .iter()
        .find_map(|format| {
            let data = pasteboard.dataForType(&NSString::from_str(format))?;
            (data.len() <= MAX_GIF_BYTES)
                .then(|| data.to_vec())
                .filter(|bytes| is_gif(bytes))
        })
}

#[cfg(target_os = "windows")]
pub(super) fn read_data() -> Option<Vec<u8>> {
    use clipboard_win::{Clipboard, raw};

    let _clipboard = Clipboard::new_attempts(3).ok()?;
    ["GIF", "image/gif"].iter().find_map(|format| {
        let format = raw::register_format(format)?.get();
        let size = raw::size(format)?.get();
        if size > MAX_GIF_BYTES {
            return None;
        }
        let mut bytes = vec![0; size];
        let read = raw::get(format, &mut bytes).ok()?;
        bytes.truncate(read);
        is_gif(&bytes).then_some(bytes)
    })
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(super) fn read_data() -> Option<Vec<u8>> {
    None
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn is_gif(bytes: &[u8]) -> bool {
    bytes.starts_with(b"GIF89a") || bytes.starts_with(b"GIF87a")
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub(super) fn read_files() -> Vec<PathBuf> {
    use crate::canvas::video::video_extension;

    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.get().file_list())
        .unwrap_or_default()
        .into_iter()
        .filter(|path| {
            video_extension(path).is_some()
                || path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("gif"))
        })
        .collect()
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub(super) fn read_files() -> Vec<PathBuf> {
    Vec::new()
}
