//! Copying clips as files, the way Explorer's Copy does, so that they can be
//! pasted into a chat (Discord, for example) or a folder.

use std::path::PathBuf;

/// Puts `paths` on the clipboard as files. `Err` where unsupported (the caller
/// then copies the paths as text).
#[allow(unused_variables)]
pub fn copy_files(paths: &[PathBuf]) -> Result<(), String> {
    #[cfg(windows)]
    {
        win::copy_files(paths)
    }
    #[cfg(not(windows))]
    {
        Err("unsupported".into())
    }
}

/// The `CF_HDROP` payload after its `DROPFILES` header: the paths as UTF-16,
/// each terminated, and the list terminated by an empty path.
#[cfg_attr(not(windows), allow(dead_code))]
fn file_list(paths: &[PathBuf]) -> Vec<u16> {
    let mut list: Vec<u16> = Vec::new();
    for p in paths {
        list.extend(p.as_os_str().to_string_lossy().encode_utf16());
        list.push(0);
    }
    list.push(0);
    list
}

#[cfg(windows)]
mod win {
    use std::path::PathBuf;
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::UI::Shell::DROPFILES;

    const CF_HDROP: u32 = 15;

    pub fn copy_files(paths: &[PathBuf]) -> Result<(), String> {
        let list = super::file_list(paths);
        let header = std::mem::size_of::<DROPFILES>();
        let size = header + list.len() * 2;
        // SAFETY: the block is allocated with `size` bytes and written within it;
        // the clipboard takes ownership only when SetClipboardData succeeds.
        unsafe {
            let block: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, size).map_err(|e| e.message())?;
            let ptr = GlobalLock(block) as *mut u8;
            if ptr.is_null() {
                let _ = GlobalFree(Some(block));
                return Err("Could not allocate memory".into());
            }
            ptr.cast::<DROPFILES>().write_unaligned(DROPFILES {
                pFiles: header as u32,
                fWide: true.into(),
                ..Default::default()
            });
            std::ptr::copy_nonoverlapping(
                list.as_ptr().cast::<u8>(),
                ptr.add(header),
                list.len() * 2,
            );
            let _ = GlobalUnlock(block);

            // Another program may hold the clipboard for a moment.
            let mut opened = false;
            for _ in 0..10 {
                if OpenClipboard(None).is_ok() {
                    opened = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if !opened {
                let _ = GlobalFree(Some(block));
                return Err("The clipboard is in use by another program".into());
            }
            let _ = EmptyClipboard();
            let result = SetClipboardData(CF_HDROP, Some(HANDLE(block.0)));
            let _ = CloseClipboard();
            if let Err(e) = result {
                let _ = GlobalFree(Some(block));
                return Err(e.message());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_is_double_terminated() {
        let list = file_list(&[PathBuf::from("a.mp4"), PathBuf::from("b.mp4")]);
        let text: Vec<u16> = "a.mp4\0b.mp4\0\0".encode_utf16().collect();
        assert_eq!(list, text);
    }
}

#[cfg(all(test, windows))]
mod live {
    /// Puts files from `REPLAYRACK_TEST_FILES` (separated by `;`) on the clipboard.
    #[test]
    #[ignore]
    fn copy_to_clipboard() {
        let files: Vec<std::path::PathBuf> = std::env::var("REPLAYRACK_TEST_FILES")
            .unwrap()
            .split(';')
            .map(Into::into)
            .collect();
        super::copy_files(&files).unwrap();
    }
}
