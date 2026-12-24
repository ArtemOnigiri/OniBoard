use bevy::{prelude::*, window::RawHandleWrapper};
use uuid::Uuid;

#[derive(Resource)]
pub(super) struct BoardClipboard<T: Send + Sync + 'static> {
    contents: Option<(Uuid, T)>,
    marker: ClipboardMarker,
}

impl<T: Send + Sync + 'static> Default for BoardClipboard<T> {
    fn default() -> Self {
        Self {
            contents: None,
            marker: ClipboardMarker::System(SystemClipboard::default()),
        }
    }
}

impl<T: Send + Sync + 'static> BoardClipboard<T> {
    pub(super) fn copy(&mut self, objects: T, _window: Option<&RawHandleWrapper>) {
        let token = Uuid::new_v4();
        // Keep snapshots and their shared assets in memory. The system clipboard only
        // identifies the current copy so a later external copy can take precedence.
        let written = match &mut self.marker {
            #[cfg(target_os = "windows")]
            ClipboardMarker::System(clipboard) => clipboard.write(token, _window),
            #[cfg(not(target_os = "windows"))]
            ClipboardMarker::System(clipboard) => clipboard.write(token),
            #[cfg(test)]
            ClipboardMarker::Memory(marker) => {
                *marker = Some(token);
                true
            }
        };
        if written {
            self.contents = Some((token, objects));
        } else {
            warn!("Could not copy board objects to the clipboard");
        }
    }

    pub(super) fn read(&mut self) -> Option<&T> {
        let (token, objects) = self.contents.as_ref()?;
        let marker = match &mut self.marker {
            ClipboardMarker::System(clipboard) => clipboard.read(),
            #[cfg(test)]
            ClipboardMarker::Memory(marker) => *marker,
        };
        (marker == Some(*token)).then_some(objects)
    }

    #[cfg(test)]
    pub(super) fn in_memory() -> Self {
        Self {
            contents: None,
            marker: ClipboardMarker::Memory(None),
        }
    }

    #[cfg(test)]
    pub(super) fn replace_with_external_copy(&mut self) {
        self.marker = ClipboardMarker::Memory(None);
    }
}

enum ClipboardMarker {
    System(SystemClipboard),
    #[cfg(test)]
    Memory(Option<Uuid>),
}

#[derive(Default)]
struct SystemClipboard {
    #[cfg(target_os = "linux")]
    arboard: Option<arboard::Clipboard>,
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    token: Option<Uuid>,
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
const BOARD_OBJECTS_FORMAT: &str = "org.board.objects";

#[cfg(target_os = "macos")]
impl SystemClipboard {
    fn write(&mut self, token: Uuid) -> bool {
        use objc2_app_kit::NSPasteboard;
        use objc2_foundation::{NSData, NSString};

        let clipboard = NSPasteboard::generalPasteboard();
        clipboard.clearContents();
        clipboard.setData_forType(
            Some(&NSData::with_bytes(token.as_bytes())),
            &NSString::from_str(BOARD_OBJECTS_FORMAT),
        )
    }

    fn read(&mut self) -> Option<Uuid> {
        use objc2_app_kit::NSPasteboard;
        use objc2_foundation::NSString;

        let clipboard = NSPasteboard::generalPasteboard();
        let data = clipboard.dataForType(&NSString::from_str(BOARD_OBJECTS_FORMAT))?;
        (data.len() == 16)
            .then(|| Uuid::from_slice(&data.to_vec()).ok())
            .flatten()
    }
}

#[cfg(target_os = "windows")]
impl SystemClipboard {
    fn write(&mut self, token: Uuid, window: Option<&RawHandleWrapper>) -> bool {
        use clipboard_win::{Clipboard, raw};
        use wgpu::rwh::RawWindowHandle;

        // raw::set empties the clipboard first. Win32 needs an owner for the
        // following SetClipboardData, so never clear it without a live HWND.
        let Some(RawWindowHandle::Win32(handle)) = window.map(RawHandleWrapper::get_window_handle)
        else {
            return false;
        };
        let Some(format) = raw::register_format(BOARD_OBJECTS_FORMAT) else {
            return false;
        };
        let Ok(_clipboard) = Clipboard::new_attempts_for(handle.hwnd.get() as *mut _, 3) else {
            return false;
        };
        raw::set(format.get(), token.as_bytes()).is_ok()
    }

    fn read(&mut self) -> Option<Uuid> {
        use clipboard_win::{Clipboard, raw};

        let format = raw::register_format(BOARD_OBJECTS_FORMAT)?.get();
        let _clipboard = Clipboard::new_attempts(3).ok()?;
        let mut bytes = [0; 16];
        let read = raw::get(format, &mut bytes).ok()?;
        (read == bytes.len()).then(|| Uuid::from_bytes(bytes))
    }
}

#[cfg(target_os = "linux")]
impl SystemClipboard {
    fn write(&mut self, token: Uuid) -> bool {
        if self.arboard.is_none() {
            self.arboard = arboard::Clipboard::new().ok();
        }
        // arboard supports HTML on Linux. A comment preserves the marker without
        // providing visible text or an image to other applications.
        self.arboard.as_mut().is_some_and(|clipboard| {
            clipboard
                .set_html(format!("<!--board-objects:{token}-->"), None)
                .is_ok()
        })
    }

    fn read(&mut self) -> Option<Uuid> {
        let html = self.arboard.as_mut()?.get().html().ok()?;
        let token = html
            .strip_prefix("<!--board-objects:")?
            .strip_suffix("-->")?;
        Uuid::parse_str(token).ok()
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
impl SystemClipboard {
    fn write(&mut self, token: Uuid) -> bool {
        self.token = Some(token);
        true
    }

    fn read(&mut self) -> Option<Uuid> {
        self.token
    }
}
