//! A small dialog that shows the device id of a freshly installed agent.
//!
//! A stealth build deliberately keeps the host free of any visible artefact,
//! but whoever just deployed it still has to learn the id to be able to
//! connect. This window is that one moment: it is shown once, right after the
//! install finished, it carries a copy button and a close button, and closing
//! it ends the process. Nothing of it survives the install, and the boot path
//! - the service and the "--server" process it supervises - never opens a
//! window at all.

use hbb_common::{config::Config, log};
use std::mem::zeroed;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::time::Duration;
use winapi::shared::minwindef::{BOOL, HINSTANCE, LPARAM, LRESULT, UINT, WPARAM};
use winapi::shared::windef::{HMENU, HWND};
use winapi::um::libloaderapi::GetModuleHandleW;
use winapi::um::wingdi::{
    CreateFontW, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH,
    FW_BOLD, OUT_DEFAULT_PRECIS,
};
use winapi::um::winuser::*;

const WINDOW_CLASS_NAME: &str = "RustDeskDeviceIdWindow";
const CONTROL_ID_COPY: usize = 1001;
const CONTROL_ID_CLOSE: usize = 1002;

static DEVICE_ID: OnceLock<String> = OnceLock::new();

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Read the device id, preferring the one the running server settled on.
///
/// The id lives in the "--server" process in the user session, and the service
/// only starts that process a moment after the install script finished. The
/// first read can therefore still be answered by the local configuration, and
/// a locally generated id may differ from the one the server picks up. So the
/// value is only accepted once two consecutive reads agree.
fn fetch_device_id() -> String {
    let mut previous = String::new();
    for _ in 0..15 {
        std::thread::sleep(Duration::from_millis(1000));
        let id = crate::ipc::get_id();
        if !id.is_empty() && id == previous {
            return id;
        }
        previous = id;
    }
    if previous.is_empty() {
        Config::get_id()
    } else {
        previous
    }
}

fn copy_id_to_clipboard() {
    let id = DEVICE_ID.get().cloned().unwrap_or_default();
    if id.is_empty() {
        return;
    }
    use arboard::Clipboard as ClipboardContext;
    match ClipboardContext::new() {
        Ok(mut ctx) => {
            if let Err(err) = ctx.set_text(id.clone()) {
                log::error!("Failed to copy the device id to the clipboard: {err}");
            }
        }
        Err(err) => log::error!("Failed to open the clipboard: {err}"),
    }
}

unsafe extern "system" fn id_window_proc(
    hwnd: HWND,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => {
            create_controls(hwnd);
            0
        }
        WM_COMMAND => match wparam & 0xffff {
            CONTROL_ID_COPY => {
                copy_id_to_clipboard();
                0
            }
            CONTROL_ID_CLOSE => {
                DestroyWindow(hwnd);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        },
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn create_controls(hwnd: HWND) {
    let instance: HINSTANCE = GetModuleHandleW(null());
    let id = DEVICE_ID.get().map(|s| s.as_str()).unwrap_or("");
    let static_class = wide("STATIC");
    let button_class = wide("BUTTON");

    CreateWindowExW(
        0,
        static_class.as_ptr(),
        wide("设备 ID (Device ID)").as_ptr(),
        WS_CHILD | WS_VISIBLE,
        16,
        12,
        328,
        20,
        hwnd,
        null_mut(),
        instance,
        null_mut(),
    );

    let value = CreateWindowExW(
        0,
        static_class.as_ptr(),
        wide(id).as_ptr(),
        WS_CHILD | WS_VISIBLE | SS_CENTER | WS_BORDER,
        16,
        36,
        328,
        30,
        hwnd,
        null_mut(),
        instance,
        null_mut(),
    );

    let font = CreateFontW(
        -20,
        0,
        0,
        0,
        FW_BOLD,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        CLEARTYPE_QUALITY,
        DEFAULT_PITCH,
        null(),
    );
    if !font.is_null() {
        SendMessageW(value, WM_SETFONT, font as usize, 1);
    }

    CreateWindowExW(
        0,
        static_class.as_ptr(),
        wide("在控制端输入此 ID 即可连接本机").as_ptr(),
        WS_CHILD | WS_VISIBLE,
        16,
        72,
        328,
        18,
        hwnd,
        null_mut(),
        instance,
        null_mut(),
    );

    CreateWindowExW(
        0,
        button_class.as_ptr(),
        wide("复制 ID (Copy)").as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
        128,
        100,
        96,
        28,
        hwnd,
        CONTROL_ID_COPY as HMENU,
        instance,
        null_mut(),
    );

    CreateWindowExW(
        0,
        button_class.as_ptr(),
        wide("关闭 (Close)").as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
        232,
        100,
        96,
        28,
        hwnd,
        CONTROL_ID_CLOSE as HMENU,
        instance,
        null_mut(),
    );
}

unsafe fn run_window() {
    let instance: HINSTANCE = GetModuleHandleW(null());
    let class_name = wide(WINDOW_CLASS_NAME);
    let class = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(id_window_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: null_mut(),
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hbrBackground: GetSysColorBrush(COLOR_WINDOW),
        lpszMenuName: null(),
        lpszClassName: class_name.as_ptr(),
    };
    if RegisterClassW(&class) == 0 {
        log::error!("Failed to register the device id window class");
        return;
    }

    let title = wide(&format!("{} - 设备 ID", crate::get_app_name()));
    let hwnd = CreateWindowExW(
        0,
        class_name.as_ptr(),
        title.as_ptr(),
        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        380,
        180,
        null_mut(),
        null_mut(),
        instance,
        null_mut(),
    );
    if hwnd.is_null() {
        log::error!("Failed to create the device id window");
        return;
    }

    ShowWindow(hwnd, SW_SHOW);
    SetForegroundWindow(hwnd);

    let mut msg: MSG = zeroed();
    loop {
        let result: BOOL = GetMessageW(&mut msg, null_mut(), 0, 0);
        if result <= 0 {
            break;
        }
        TranslateMessage(&mut msg);
        DispatchMessageW(&mut msg);
    }
}

/// Show the device id of this machine in a window the operator can read and
/// close. Blocks until the window is closed, then the caller - a short lived
/// process of its own - ends.
pub fn show_device_id_window() {
    let id = fetch_device_id();
    if id.is_empty() {
        log::error!("Failed to determine the device id");
        return;
    }
    if DEVICE_ID.set(id).is_err() {
        return;
    }
    unsafe {
        run_window();
    }
}
