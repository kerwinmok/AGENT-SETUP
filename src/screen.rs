//! Taking pictures of the screen, and moving the mouse and typing for someone far away.
//!
//! All of it talks to Windows directly, like `awake.rs`. Windows keeps two things out of
//! reach for normal programs: the lock screen and its own admin prompts.

use std::mem::size_of;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    EnumDisplayMonitors, GetDC, HALFTONE, HBITMAP, HDC, HMONITOR, ReleaseDC, SRCCOPY, SelectObject, SetStretchBltMode,
    StretchBlt,
};
use windows_sys::Win32::System::StationsAndDesktops::{CloseDesktop, DESKTOP_SWITCHDESKTOP, OpenInputDesktop};
use windows_sys::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_SWAPBUTTON, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};

/// One monitor, in real pixels.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Screen {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Count in real pixels everywhere, also on a zoomed screen. Call this once, at the start.
pub fn use_real_pixels() {
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// Every monitor, the main one first. Windows always puts the main one at 0, 0.
pub fn screens() -> Vec<Screen> {
    unsafe extern "system" fn add(_: HMONITOR, _: HDC, area: *mut RECT, list: LPARAM) -> i32 {
        // Windows hands back the list that we passed in below
        let (list, area) = unsafe { (&mut *(list as *mut Vec<Screen>), &*area) };
        list.push(Screen {
            x: area.left,
            y: area.top,
            width: area.right - area.left,
            height: area.bottom - area.top,
        });
        1 // go on with the next one
    }
    let mut list: Vec<Screen> = Vec::new();
    unsafe { EnumDisplayMonitors(null_mut(), null_mut(), Some(add), &raw mut list as LPARAM) };
    list.sort_by_key(|screen| (screen.x, screen.y) != (0, 0));
    list
}

/// True while Windows shows its lock screen or an admin prompt.
pub fn is_locked() -> bool {
    unsafe {
        let desktop = OpenInputDesktop(0, 0, DESKTOP_SWITCHDESKTOP);
        if desktop.is_null() {
            return true;
        }
        CloseDesktop(desktop);
    }
    false
}

/// Where the mouse is.
pub fn mouse() -> (i32, i32) {
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) };
    (point.x, point.y)
}

// --- pictures ---------------------------------------------------------------------------

/// Copies the screen into its own memory, already shrunk to the size we want to send.
pub struct Camera {
    canvas: HDC,
    bitmap: HBITMAP,
    pixels: *const u8,
    width: i32,
    height: i32,
}

impl Camera {
    pub fn new(width: i32, height: i32) -> Option<Camera> {
        let (width, height) = (width.max(1), height.max(1));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // negative means the top row comes first
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let canvas = CreateCompatibleDC(null_mut());
            let mut pixels = null_mut();
            let bitmap = CreateDIBSection(canvas, &info, DIB_RGB_COLORS, &mut pixels, null_mut(), 0);
            if bitmap.is_null() || pixels.is_null() {
                DeleteDC(canvas);
                return None;
            }
            SelectObject(canvas, bitmap);
            SetStretchBltMode(canvas, HALFTONE); // smooth when it gets smaller
            Some(Camera { canvas, bitmap, pixels: pixels.cast(), width, height })
        }
    }

    pub fn size(&self) -> (i32, i32) {
        (self.width, self.height)
    }

    /// Take a picture. Each pixel is blue, green, red and one unused byte.
    pub fn shoot(&mut self, screen: Screen) -> Option<&[u8]> {
        unsafe {
            let source = GetDC(null_mut());
            let Screen { x, y, width, height } = screen;
            let done =
                StretchBlt(self.canvas, 0, 0, self.width, self.height, source, x, y, width, height, SRCCOPY) != 0;
            ReleaseDC(null_mut(), source);
            // the memory belongs to our bitmap, which lives as long as this Camera
            let length = self.width as usize * self.height as usize * 4;
            done.then(|| std::slice::from_raw_parts(self.pixels, length))
        }
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        unsafe {
            DeleteDC(self.canvas);
            DeleteObject(self.bitmap);
        }
    }
}

// --- mouse and keyboard -----------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

fn send(events: &[INPUT]) {
    unsafe { SendInput(events.len() as u32, events.as_ptr(), size_of::<INPUT>() as i32) };
}

fn mouse_event(flags: MOUSE_EVENT_FLAGS, x: i32, y: i32, data: i32) {
    let mi = MOUSEINPUT { dx: x, dy: y, mouseData: data as u32, dwFlags: flags, ..Default::default() };
    send(&[INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi } }]);
}

/// Put the mouse on a point of a screen. 0, 0 is its top left corner and 1, 1 the bottom right.
pub fn point_at(screen: Screen, across: f64, down: f64) {
    let part = |share: f64, length: i32| (share.clamp(0.0, 1.0) * f64::from(length - 1)).round();
    let measures = [SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN];
    let [left, top, width, height] = measures.map(|what| f64::from(unsafe { GetSystemMetrics(what) }));
    // Windows counts from 0 to 65535 over all monitors together
    let scale = |pixel: f64, start: f64, length: f64| ((pixel - start) * 65535.0 / (length - 1.0).max(1.0)).round() as i32;
    let x = scale(f64::from(screen.x) + part(across, screen.width), left, width);
    let y = scale(f64::from(screen.y) + part(down, screen.height), top, height);
    mouse_event(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, x, y, 0);
}

pub fn press(button: Button, down: bool) {
    let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0; // set up for a left-handed mouse
    let button = match button {
        Button::Left if swapped => Button::Right,
        Button::Right if swapped => Button::Left,
        other => other,
    };
    let flag = match (button, down) {
        (Button::Left, true) => MOUSEEVENTF_LEFTDOWN,
        (Button::Left, false) => MOUSEEVENTF_LEFTUP,
        (Button::Right, true) => MOUSEEVENTF_RIGHTDOWN,
        (Button::Right, false) => MOUSEEVENTF_RIGHTUP,
        (Button::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
        (Button::Middle, false) => MOUSEEVENTF_MIDDLEUP,
    };
    mouse_event(flag, 0, 0, 0);
}

/// One notch of a mouse wheel is 120. Positive scrolls up, or to the right.
pub fn scroll(up: i32, right: i32) {
    if up != 0 {
        mouse_event(MOUSEEVENTF_WHEEL, 0, 0, up);
    }
    if right != 0 {
        mouse_event(MOUSEEVENTF_HWHEEL, 0, 0, right);
    }
}

fn key_event(key: VIRTUAL_KEY, letter: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    let ki = KEYBDINPUT { wVk: key, wScan: letter, dwFlags: flags, ..Default::default() };
    INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } }
}

/// Type any text, whatever keyboard layout the PC has.
pub fn write(text: &str) {
    for letter in text.encode_utf16() {
        match letter {
            0x0a => tap(VK_RETURN, &[]),
            0x0d => {}
            0x09 => tap(VK_TAB, &[]),
            _ => send(&[
                key_event(0, letter, KEYEVENTF_UNICODE),
                key_event(0, letter, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
            ]),
        }
    }
}

/// Press and let go of a key while others, like Ctrl, are held down.
fn tap(key: VIRTUAL_KEY, held: &[VIRTUAL_KEY]) {
    // Windows wants to know which keys sit outside the main block
    let far = [VK_LEFT, VK_RIGHT, VK_UP, VK_DOWN, VK_HOME, VK_END, VK_PRIOR, VK_NEXT, VK_DELETE, VK_INSERT, VK_LWIN];
    let flag = |key| if far.contains(&key) { KEYEVENTF_EXTENDEDKEY } else { 0 };
    let down = held.iter().chain([&key]).map(|&key| key_event(key, 0, flag(key)));
    let up = [&key].into_iter().chain(held.iter().rev()).map(|&key| key_event(key, 0, flag(key) | KEYEVENTF_KEYUP));
    send(&down.chain(up).collect::<Vec<_>>());
}

/// Press a key by the name that web browsers give it. False if we don't know it.
pub fn press_key(name: &str, ctrl: bool, alt: bool, shift: bool, win: bool) -> bool {
    let Some(key) = key_code(name) else { return false };
    let held = [(ctrl, VK_CONTROL), (alt, VK_MENU), (shift, VK_SHIFT), (win, VK_LWIN)];
    let held: Vec<_> = held.into_iter().filter(|(down, _)| *down).map(|(_, key)| key).collect();
    tap(key, &held);
    true
}

fn key_code(name: &str) -> Option<VIRTUAL_KEY> {
    if let [letter] = name.as_bytes()
        && letter.is_ascii_alphanumeric()
    {
        return Some(letter.to_ascii_uppercase().into()); // these codes are the same as in ASCII
    }
    if let Some(Ok(number @ 1..=12)) = name.strip_prefix('F').map(str::parse::<u16>) {
        return Some(VK_F1 + number - 1);
    }
    Some(match name {
        "Enter" => VK_RETURN,
        "Escape" => VK_ESCAPE,
        "Backspace" => VK_BACK,
        "Delete" => VK_DELETE,
        "Insert" => VK_INSERT,
        "Tab" => VK_TAB,
        " " => VK_SPACE,
        "ArrowLeft" => VK_LEFT,
        "ArrowRight" => VK_RIGHT,
        "ArrowUp" => VK_UP,
        "ArrowDown" => VK_DOWN,
        "Home" => VK_HOME,
        "End" => VK_END,
        "PageUp" => VK_PRIOR,
        "PageDown" => VK_NEXT,
        "Meta" => VK_LWIN,
        "=" | "+" => VK_OEM_PLUS,
        "-" => VK_OEM_MINUS,
        "," => VK_OEM_COMMA,
        "." => VK_OEM_PERIOD,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_the_keys_a_browser_sends() {
        assert_eq!(key_code("c"), Some(0x43));
        assert_eq!(key_code("C"), Some(0x43));
        assert_eq!(key_code("7"), Some(0x37));
        assert_eq!(key_code("F5"), Some(VK_F5));
        assert_eq!(key_code("F"), Some(0x46));
        assert_eq!(key_code("F13"), None);
        assert_eq!(key_code("é"), None);
        assert_eq!(key_code(""), None);
        assert_eq!(key_code("Enter"), Some(VK_RETURN));
    }
}
