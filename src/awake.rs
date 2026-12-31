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
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey, VK_ESCAPE, VK_LBUTTON, VK_RBUTTON,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, FindWindowW, GWL_EXSTYLE, GetMessageW, GetSystemMetrics,
    HWND_TOPMOST, KillTimer, LWA_ALPHA, MSG, PostQuitMessage, RegisterClassW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SMTO_ABORTIFHUNG, SWP_SHOWWINDOW, SendMessageTimeoutW, SetCursor,
    SetForegroundWindow, SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowLongPtrW,
    SetWindowPos, WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WM_APP, WM_DISPLAYCHANGE, WM_HOTKEY, WM_LBUTTONDOWN,
    WM_RBUTTONDOWN, WM_SETCURSOR, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows_sys::core::{PCWSTR, w};

use crate::board::{Result, fail, quiet};

const NAME: PCWSTR = w!("crew-black-screen");
/// "Layered" is what allows clicks to fall through the window for a moment.
const LOOK: WINDOW_EX_STYLE = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED;
/// Our own message: someone far away is about to click or type.
const LET_THROUGH: u32 = WM_APP + 1;
/// Milliseconds until the black screen is solid again.
const MOMENT: u32 = 500;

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
        let window =
            CreateWindowExW(LOOK, NAME, NAME, WS_POPUP, 0, 0, 0, 0, null_mut(), null_mut(), null_mut(), null());
        if window.is_null() {
            return fail("can't open the black screen");
        }
        SetLayeredWindowAttributes(window, 0, 255, LWA_ALPHA); // fully solid
        // black for the people in the room, but your phone sees what is behind it
        SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE);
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

/// Call this before clicking or typing for someone far away. Otherwise that would only
/// close the black screen, and never reach the program behind it.
pub fn let_through() {
    unsafe {
        let window = FindWindowW(NAME, null());
        if !window.is_null() {
            // waits until the black screen has done it
            SendMessageTimeoutW(window, LET_THROUGH, 0, 0, SMTO_ABORTIFHUNG, 200, null_mut());
        }
    }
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
            LET_THROUGH => {
                SetWindowLongPtrW(window, GWL_EXSTYLE, (LOOK | WS_EX_TRANSPARENT) as isize);
                UnregisterHotKey(window, 1); // so that Esc from the phone gets through too
                SetTimer(window, 1, MOMENT, None);
            }
            WM_TIMER => {
                let held = [VK_LBUTTON, VK_RBUTTON].iter().any(|key| GetAsyncKeyState((*key).into()) < 0);
                if !held {
                    KillTimer(window, 1);
                    SetWindowLongPtrW(window, GWL_EXSTYLE, LOOK as isize);
                    RegisterHotKey(window, 1, MOD_NOREPEAT, VK_ESCAPE.into());
                }
            }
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
