//! The clipboard's text.

use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::core::Result;

const CF_UNICODETEXT: u32 = 13;

/// The clipboard while it's open. Dropping it closes it.
struct Open;

impl Open {
    /// Another program may have it open for a moment, so this tries a few
    /// times. `owner` is one of the app's windows.
    fn new(owner: Option<isize>) -> Result<Open> {
        let mut tries = 0;
        loop {
            // SAFETY: a plain call; a stale handle just fails.
            match unsafe { OpenClipboard(owner.map(|h| HWND(h as _))) } {
                Ok(()) => return Ok(Open),
                Err(e) if tries == 10 => return Err(e),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
            tries += 1;
        }
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: we opened it on this thread.
        let _ = unsafe { CloseClipboard() };
    }
}

/// Changes whenever the clipboard does.
pub fn sequence() -> u32 {
    // SAFETY: a plain call.
    unsafe { GetClipboardSequenceNumber() }
}

/// The text on the clipboard, if it holds any.
pub fn text() -> Option<String> {
    let _open = Open::new(None).ok()?;
    // SAFETY: the clipboard is open, so the memory it hands out stays; it's
    // read within its size while locked.
    unsafe {
        let memory = HGLOBAL(GetClipboardData(CF_UNICODETEXT).ok()?.0);
        let data = GlobalLock(memory) as *const u16;
        if data.is_null() {
            return None;
        }
        let units = std::slice::from_raw_parts(data, GlobalSize(memory) / 2);
        let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
        let text = String::from_utf16_lossy(&units[..end]);
        let _ = GlobalUnlock(memory);
        Some(text)
    }
}

/// Puts `text` on the clipboard, for a window of the app.
pub fn set_text(owner: isize, text: &str) -> Result<()> {
    let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let _open = Open::new(Some(owner))?;
    // SAFETY: the memory is as big as what's copied into it, and is the
    // clipboard's from `SetClipboardData` on.
    unsafe {
        EmptyClipboard()?;
        let memory = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2)?;
        let data = GlobalLock(memory) as *mut u16;
        if data.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        std::ptr::copy_nonoverlapping(units.as_ptr(), data, units.len());
        let _ = GlobalUnlock(memory);
        SetClipboardData(CF_UNICODETEXT, Some(HANDLE(memory.0)))?;
    }
    Ok(())
}
