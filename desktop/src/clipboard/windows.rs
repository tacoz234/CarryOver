use super::{Clipboard, Content, dib};
use anyhow::{Context, Result, bail};
use std::thread::sleep;
use std::time::Duration;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, WAIT_FAILED};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{CF_DIB, CF_UNICODETEXT};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, MSG,
    MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_POSTMESSAGE, QS_SENDMESSAGE,
    WM_CLIPBOARDUPDATE,
};
use windows::core::{PCWSTR, w};

pub struct WindowsClipboard;

#[derive(Debug)]
pub struct InvalidImage;

impl std::fmt::Display for InvalidImage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("unsupported or invalid clipboard image")
    }
}

struct Listener(HWND);

thread_local! {
    static LISTENER: Option<Listener> = Listener::new().ok();
}

impl Listener {
    fn new() -> windows::core::Result<Self> {
        unsafe {
            let window = CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!(""),
                Default::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )?;
            if let Err(error) = AddClipboardFormatListener(window) {
                let _ = DestroyWindow(window);
                return Err(error);
            }
            Ok(Self(window))
        }
    }

    fn drain(&self) -> bool {
        let mut message = MSG::default();
        let mut changed = false;
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() } {
            if message.hwnd == self.0 && message.message == WM_CLIPBOARDUPDATE {
                changed = true;
            } else {
                unsafe {
                    DispatchMessageW(&message);
                }
            }
        }
        changed
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        unsafe {
            let _ = RemoveClipboardFormatListener(self.0);
            let _ = DestroyWindow(self.0);
        }
    }
}

/// Holds the clipboard open. Other apps hold it briefly too, hence the retries.
struct OpenGuard;

impl OpenGuard {
    fn acquire() -> Result<Self> {
        for _ in 0..10 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(Self);
            }
            sleep(Duration::from_millis(20));
        }
        bail!("another app is holding the clipboard open")
    }
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn format(name: PCWSTR) -> u32 {
    unsafe { RegisterClipboardFormatW(name) }
}

fn available(format: u32) -> bool {
    format != 0 && unsafe { IsClipboardFormatAvailable(format) }.is_ok()
}

/// Formats that mark content as not for syncing. Password managers set these.
fn marked_private() -> Result<bool> {
    if available(format(w!("ExcludeClipboardContentFromMonitorProcessing")))
        || available(format(w!("Clipboard Viewer Ignore")))
    {
        return Ok(true);
    }
    // Windows' own opt-outs from clipboard history and cloud sync: a DWORD
    // of 0 means "keep this off other devices", which is what Carryover does.
    for name in [
        w!("CanUploadToCloudClipboard"),
        w!("CanIncludeInClipboardHistory"),
    ] {
        let format = format(name);
        if available(format) {
            let _open = OpenGuard::acquire()?;
            if bytes(format)?.iter().take(4).all(|&byte| byte == 0) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Copies a format's bytes. Must be called with the clipboard open.
fn bytes(format: u32) -> Result<Vec<u8>> {
    let data = unsafe { GetClipboardData(format) }.context("reading the clipboard")?;
    let global = HGLOBAL(data.0);
    unsafe {
        let locked = GlobalLock(global) as *const u8;
        if locked.is_null() {
            bail!("could not lock clipboard memory");
        }
        let copy = std::slice::from_raw_parts(locked, GlobalSize(global)).to_vec();
        let _ = GlobalUnlock(global);
        Ok(copy)
    }
}

/// Puts bytes on the clipboard. Must be called with the clipboard open and emptied.
fn put(format: u32, data: &[u8]) -> Result<()> {
    unsafe {
        let global = GlobalAlloc(GMEM_MOVEABLE, data.len()).context("allocating")?;
        let locked = GlobalLock(global) as *mut u8;
        if locked.is_null() {
            let _ = GlobalFree(Some(global));
            bail!("could not lock clipboard memory");
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), locked, data.len());
        let _ = GlobalUnlock(global);
        // The system owns the memory once SetClipboardData succeeds.
        if let Err(error) = SetClipboardData(format, Some(HANDLE(global.0))) {
            let _ = GlobalFree(Some(global));
            return Err(error).context("writing the clipboard");
        }
    }
    Ok(())
}

impl Clipboard for WindowsClipboard {
    fn wait_for_change(&self, timeout: Duration) {
        LISTENER.with(|listener| {
            let Some(listener) = listener else {
                return sleep(timeout);
            };
            if listener.drain() {
                return;
            }
            let result = unsafe {
                let reconciliation = timeout.saturating_mul(8).as_millis().min(2_000) as u32;
                MsgWaitForMultipleObjectsEx(
                    None,
                    reconciliation,
                    QS_POSTMESSAGE | QS_SENDMESSAGE,
                    Default::default(),
                )
            };
            if result == WAIT_FAILED {
                sleep(timeout);
            } else {
                listener.drain();
            }
        });
    }

    fn change_token(&self) -> u64 {
        unsafe { GetClipboardSequenceNumber() as u64 }
    }

    fn read(&self) -> Result<Option<Content>> {
        if marked_private()? {
            return Ok(None);
        }
        let text = CF_UNICODETEXT.0 as u32;
        let png = format(w!("PNG"));
        let dib = CF_DIB.0 as u32;
        if available(text) {
            let _open = OpenGuard::acquire()?;
            let raw = bytes(text)?;
            let units: Vec<u16> = raw
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&pair| u16::from_le_bytes(pair))
                .collect();
            let len = units.iter().position(|&u| u == 0).unwrap_or(units.len());
            return Ok(Some(Content::Text(String::from_utf16_lossy(&units[..len]))));
        }
        if available(png) {
            let mut raw = {
                let _open = OpenGuard::acquire()?;
                bytes(png)?
            };
            raw.truncate(dib::trim_png(&raw).len());
            return Ok(Some(Content::Image(raw)));
        }
        if available(dib) {
            let raw = {
                let _open = OpenGuard::acquire()?;
                bytes(dib)?
            };
            return Ok(Some(Content::Image(dib::dib_to_png(&raw)?)));
        }
        Ok(None)
    }

    fn write(&self, content: &Content) -> Result<()> {
        // Converted before opening, so the clipboard isn't held during the work.
        let bitmap = match content {
            Content::Image(png) => dib::optional_bitmap(png).context(InvalidImage)?,
            Content::Text(_) => None,
        };
        let _open = OpenGuard::acquire()?;
        unsafe { EmptyClipboard() }.context("emptying the clipboard")?;
        match content {
            Content::Text(text) => {
                let units: Vec<u8> = text
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .flat_map(u16::to_le_bytes)
                    .collect();
                put(CF_UNICODETEXT.0 as u32, &units)
            }
            Content::Image(png) => {
                // Modern apps read PNG, which keeps transparency. Older ones read the bitmap.
                put(format(w!("PNG")), png)?;
                if let Some(bitmap) = bitmap {
                    put(CF_DIB.0 as u32, &bitmap)?;
                }
                Ok(())
            }
        }
    }
}
