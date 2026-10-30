//! A small dialog that shows the device id of a freshly installed agent and
//! lets the operator set the permanent password for remote access.
//!
//! A stealth build deliberately keeps the host free of any visible artefact,
//! but whoever just deployed it still has to learn the id to be able to
//! connect, and it still has to be reachable without a human at the keyboard.
//! This window is that one moment: it is shown once, right after the install
//! finished, it shows the id, it takes the permanent password, and closing it
//! ends the process. Nothing of it survives the install, and the boot path -
//! the service and the "--server" process it supervises - never opens a
//! window at all.

use hbb_common::{config::Config, log};
use std::mem::zeroed;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};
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
const CONTROL_ID_SET_PASSWORD: usize = 1003;

static DEVICE_ID: OnceLock<String> = OnceLock::new();
/// Set once the password has been accepted by the running server.
static PASSWORD_SET: AtomicBool = AtomicBool::new(false);
/// The password edit control, so the window procedure can read it.
static PASSWORD_EDIT: AtomicIsize = AtomicIsize::new(0);
/// The edit control's original window procedure, kept so the subclass can
/// forward everything it does not care about.
static PASSWORD_EDIT_PROC: AtomicIsize = AtomicIsize::new(0);
/// The text the operator typed, kept by the subclass.
///
/// A control with ES_PASSWORD refuses to hand out its text: the window manager
/// answers WM_GETTEXT with an empty string so that the password cannot be read
/// out of the control's message queue. That holds for this process as well,
/// which is exactly the process that has to submit it - and the guard does not
/// look at the style bit, so removing ES_PASSWORD for the duration of the
/// message does not help. The subclass therefore keeps its own copy of what
/// was typed, driven by the input the control receives.
static PASSWORD_TEXT: Mutex<String> = Mutex::new(String::new());
/// The status line, so the window procedure can report the outcome.
static STATUS_TEXT: AtomicIsize = AtomicIsize::new(0);
/// Set once the close button has asked for a confirmation.
static CLOSE_CONFIRM_PENDING: AtomicBool = AtomicBool::new(false);

/// Subclass of the password edit control, keeping a copy of the typed text.
unsafe extern "system" fn password_edit_proc(
    hwnd: HWND,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CHAR => {
            let ch = wparam as u16;
            // Printable characters only: the control turns the others into
            // editing commands that it handles itself.
            if ch >= 0x20 && ch != 0x7f {
                if let Some(c) = char::from_u32(ch as u32) {
                    PASSWORD_TEXT.lock().unwrap().push(c);
                }
            }
        }
        WM_KEYDOWN => {
            if wparam as u32 == 0x08 {
                // VK_BACK
                PASSWORD_TEXT.lock().unwrap().pop();
            }
        }
        WM_PASTE => {
            use arboard::Clipboard as ClipboardContext;
            if let Ok(mut ctx) = ClipboardContext::new() {
                if let Ok(text) = ctx.get_text() {
                    PASSWORD_TEXT.lock().unwrap().push_str(&text);
                }
            }
        }
        WM_CLEAR => {
            PASSWORD_TEXT.lock().unwrap().clear();
        }
        _ => {}
    }
    let original = PASSWORD_EDIT_PROC.load(Ordering::Relaxed);
    match original {
        0 => DefWindowProcW(hwnd, msg, wparam, lparam),
        proc => std::mem::transmute::<isize, WNDPROC>(proc).unwrap()(
            hwnd,
            msg,
            wparam,
            lparam,
        ),
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Read the device id of this machine.
///
/// The id the agent answers to is the one in the local configuration: the
/// running "--server" process writes it there when it generates it and reads
/// it from there on every start, so both sides always agree. Asking the server
/// over the main IPC is only needed when the local configuration does not have
/// one yet - and that call blocks for as long as no server is listening, which
/// is why it is made last and never on the way to an id that is already known.
fn fetch_device_id() -> String {
    let local = Config::get_id();
    if !local.is_empty() {
        return local;
    }
    crate::ipc::get_id()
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

fn set_status(text: &str) {
    let hwnd = STATUS_TEXT.load(Ordering::Relaxed) as HWND;
    if hwnd.is_null() {
        return;
    }
    unsafe {
        let text = wide(text);
        SetWindowTextW(hwnd, text.as_ptr());
    }
}

/// Read what the operator typed into the password field.
fn read_password() -> String {
    PASSWORD_TEXT.lock().unwrap().trim().to_owned()
}

/// Hand the typed password to the running server, which owns the agent
/// configuration and the salt.
fn submit_password() {
    let password = read_password();
    if password.is_empty() {
        set_status("密码不能为空");
        return;
    }
    match crate::ipc::set_permanent_password(password) {
        Ok(()) => {
            PASSWORD_SET.store(true, Ordering::Relaxed);
            set_status("密码已设置，远程连接请使用该密码");
            log::info!("Permanent password set from the install window");
            unsafe {
                let hwnd = PASSWORD_EDIT.load(Ordering::Relaxed) as HWND;
                if !hwnd.is_null() {
                    let empty = wide("");
                    SetWindowTextW(hwnd, empty.as_ptr());
                }
            }
        }
        Err(err) => {
            set_status(&format!("设置失败: {err}"));
            log::error!("Failed to set the permanent password: {err}");
        }
    }
}

/// Whether the agent can already be reached with a password.
fn password_is_set() -> bool {
    PASSWORD_SET.load(Ordering::Relaxed) || Config::has_permanent_password()
}

/// Decide whether the window may close.
///
/// The first press of the close button, without a password set, only warns:
/// the window stays open and the status line asks for a confirmation, so the
/// second press closes it. That keeps the warning in the same window instead of
/// a modal box, which cannot be raised from inside a window procedure without
/// breaking its message loop.
fn close_allowed() -> bool {
    if password_is_set() || CLOSE_CONFIRM_PENDING.swap(true, Ordering::Relaxed) {
        return true;
    }
    set_status("尚未设置永久密码，远程连接将无法通过密码认证。再点一次「关闭」可退出。");
    false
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
            CONTROL_ID_SET_PASSWORD => {
                submit_password();
                0
            }
            CONTROL_ID_CLOSE => {
                if !close_allowed() {
                    0
                } else {
                    DestroyWindow(hwnd);
                    0
                }
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        },
        WM_CLOSE => {
            // Without a permanent password the agent cannot be reached
            // unattended - there is no tray and no one at the keyboard to
            // accept a connection - so making that a deliberate decision is
            // worth it. A modal box cannot be raised from inside the window
            // procedure without breaking the message loop, so the close button
            // asks once and then closes on the second press.
            if !close_allowed() {
                0
            } else {
                DestroyWindow(hwnd);
                0
            }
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
    let edit_class = wide("EDIT");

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
        static_class.as_ptr(),
        wide("永久密码（远程连接时使用）").as_ptr(),
        WS_CHILD | WS_VISIBLE,
        16,
        98,
        328,
        18,
        hwnd,
        null_mut(),
        instance,
        null_mut(),
    );

    let edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        edit_class.as_ptr(),
        wide("").as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_PASSWORD | ES_AUTOHSCROLL,
        16,
        118,
        328,
        24,
        hwnd,
        null_mut(),
        instance,
        null_mut(),
    );
    PASSWORD_EDIT.store(edit as isize, Ordering::Relaxed);
    if !edit.is_null() {
        // The masked control does not hand out its text, so the edit control
        // is subclassed to be able to read what the operator typed.
        let original = SetWindowLongPtrW(edit, GWLP_WNDPROC, password_edit_proc as isize);
        PASSWORD_EDIT_PROC.store(original as isize, Ordering::Relaxed);
    }

    CreateWindowExW(
        0,
        button_class.as_ptr(),
        wide("设置密码 (Set)").as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
        16,
        152,
        100,
        28,
        hwnd,
        CONTROL_ID_SET_PASSWORD as HMENU,
        instance,
        null_mut(),
    );

    CreateWindowExW(
        0,
        button_class.as_ptr(),
        wide("复制 ID (Copy)").as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
        124,
        152,
        100,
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
        152,
        100,
        28,
        hwnd,
        CONTROL_ID_CLOSE as HMENU,
        instance,
        null_mut(),
    );

    let status = CreateWindowExW(
        0,
        static_class.as_ptr(),
        wide("").as_ptr(),
        WS_CHILD | WS_VISIBLE | SS_LEFT,
        16,
        186,
        328,
        18,
        hwnd,
        null_mut(),
        instance,
        null_mut(),
    );
    STATUS_TEXT.store(status as isize, Ordering::Relaxed);

    if password_is_set() {
        set_status("已设置永久密码，可直接修改");
    } else {
        set_status("请设置永久密码，否则无法无人值守远程连接");
    }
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

    let title = wide(&format!("{} - 设备 ID", crate::get_display_app_name()));
    let hwnd = CreateWindowExW(
        0,
        class_name.as_ptr(),
        title.as_ptr(),
        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        380,
        240,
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

/// Show the device id of this machine in a window the operator can read, set
/// the permanent password in, and close. Blocks until the window is closed,
/// then the caller - a short lived process of its own - ends.
pub fn show_device_id_window() {
    log::info!("show id window: fetching the device id");
    let id = fetch_device_id();
    log::info!("show id window: device id is {id}");
    if id.is_empty() {
        log::error!("Failed to determine the device id");
        return;
    }
    if DEVICE_ID.set(id).is_err() {
        log::error!("show id window: the device id was already set");
        return;
    }
    log::info!("show id window: creating the window");
    unsafe {
        run_window();
    }
    log::info!("show id window: closed");
}
