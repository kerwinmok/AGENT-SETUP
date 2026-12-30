//! Keeping this PC awake, and a black screen for while the agents work.
//!
//! Both talk to Windows directly. Rust can't check what happens inside Windows' own
//! functions, so calling them needs an `unsafe` block.

use std::env;
use std::process::Command;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject};
use windows_sys::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows_sys::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOD_NOREPEAT, RegisterHotKey, VK_ESCAPE};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, FindWindowW, GetMessageW, GetSystemMetrics, HWND_TOPMOST, MSG,
    PostQuitMessage, RegisterClassW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SWP_SHOWWINDOW, SetCursor, SetForegroundWindow, SetWindowPos, WM_DISPLAYCHANGE, WM_HOTKEY, WM_LBUTTONDOWN,
    WM_RBUTTONDOWN, WM_SETCURSOR, WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows_sys::core::{PCWSTR, w};

use crate::board::{Result, fail, quiet};

const NAME: PCWSTR = w!("crew-black-screen");

/// Stop Windows from going to sleep by itself, or allow it again. This lasts until the
/// thread that asked for it ends, so nothing stays changed after crew is closed.
pub fn keep(awake: bool, screen_on: bool) {
    let mut wish = ES_CONTINUOUS;
    if awake {
        wish |= ES_SYSTEM_REQUIRED;
    }
    if screen_on {
        wish |= ES_DISPLAY_REQUIRED;
    }
    unsafe { SetThreadExecutionState(wish) };
}

/// Cover every monitor in black until someone presses Esc or clicks. Without `here`, start
/// a second process for it, so that whoever asked for it doesn't have to wait.
///
/// The screen isn't switched off, because newer laptops go to sleep when that happens.
pub fn black_screen(here: bool) -> Result<()> {
    if !here {
        quiet(Command::new(env::current_exe()?).args(["dark", "--here"])).spawn()?;
        return Ok(());
    }
    unsafe {
        if !FindWindowW(NAME, null()).is_null() {
            return Ok(()); // already black
        }
        // count in real pixels, or a zoomed screen would only be covered in part
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let kind = WNDCLASSW {
            lpfnWndProc: Some(on_event),
            hbrBackground: GetStockObject(BLACK_BRUSH),
            lpszClassName: NAME,
            ..Default::default()
        };
        RegisterClassW(&kind);
        let look = WS_EX_TOPMOST | WS_EX_TOOLWINDOW;
        let window =
            CreateWindowExW(look, NAME, NAME, WS_POPUP, 0, 0, 0, 0, null_mut(), null_mut(), null_mut(), null());
        if window.is_null() {
            return fail("can't open the black screen");
        }
        cover_everything(window);
        SetForegroundWindow(window);
        // a hotkey also works when another program has the keyboard
        RegisterHotKey(window, 1, MOD_NOREPEAT, VK_ESCAPE.into());
        keep(true, true);
        let mut event = MSG::default();
        while GetMessageW(&mut event, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&event);
        }
    }
    Ok(())
}

/// The "virtual screen" is the box around all monitors together.
unsafe fn cover_everything(window: HWND) {
    unsafe {
        let measures = [SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN];
        let [x, y, width, height] = measures.map(|what| GetSystemMetrics(what));
        SetWindowPos(window, HWND_TOPMOST, x, y, width, height, SWP_SHOWWINDOW);
    }
}

/// Windows calls this for everything that happens to the black window.
unsafe extern "system" fn on_event(window: HWND, event: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match event {
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_HOTKEY => PostQuitMessage(0),
            WM_DISPLAYCHANGE => cover_everything(window), // a monitor was plugged in or out
            WM_SETCURSOR => {
                SetCursor(null_mut()); // hide the mouse
                return 1;
            }
            _ => return DefWindowProcW(window, event, wparam, lparam),
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_windows_to_stay_awake_and_takes_it_back() {
        // Windows answers with what this thread asked for before
        let asked = || unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        keep(true, false);
        assert_eq!(asked(), ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
        keep(true, true);
        assert_eq!(asked(), ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
        keep(true, true);
        keep(false, false);
        assert_eq!(asked(), ES_CONTINUOUS);
    }
}
