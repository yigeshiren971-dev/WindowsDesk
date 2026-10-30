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
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use winapi::shared::minwindef::{BOOL, HINSTANCE, LPARAM, LRESULT, UINT, WPARAM};
use winapi::shared::windef::{HBRUSH, HFONT, HMENU, HWND, RECT};
use winapi::um::libloaderapi::GetModuleHandleW;
use winapi::um::wingdi::{
    CreateFontW, CreateSolidBrush, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
    DEFAULT_PITCH, FW_BOLD, FW_NORMAL, LOGPIXELSY, OUT_DEFAULT_PRECIS, RGB, DeleteObject,
    GetDeviceCaps, SetBkColor, SetBkMode, SetTextColor, TRANSPARENT,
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
/// Tone of the status line: 0 = neutral (grey), 1 = success (green),
/// 2 = error (red), 3 = caution (amber). The colour is applied where the
/// status is drawn, no extra state is passed around.
static STATUS_KIND: AtomicUsize = AtomicUsize::new(0);
/// Handles of the statics whose text colour the window procedure picks.
static ID_VALUE_H: AtomicIsize = AtomicIsize::new(0);
static HINT_H: AtomicIsize = AtomicIsize::new(0);
static CAPTION1_H: AtomicIsize = AtomicIsize::new(0);
static CAPTION2_H: AtomicIsize = AtomicIsize::new(0);
/// The shared fonts, created once and shared by every control.
static FONT_CAPTION: AtomicIsize = AtomicIsize::new(0);
static FONT_BODY: AtomicIsize = AtomicIsize::new(0);
static FONT_ID: AtomicIsize = AtomicIsize::new(0);
static FONT_BUTTON: AtomicIsize = AtomicIsize::new(0);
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

/// The surface the id sits on: a cached white brush, created on first use.
fn white_brush() -> HBRUSH {
    static BRUSH: AtomicIsize = AtomicIsize::new(0);
    let h = BRUSH.load(Ordering::Relaxed);
    if h != 0 {
        return h as HBRUSH;
    }
    unsafe {
        let b = CreateSolidBrush(RGB(0xff, 0xff, 0xff)) as isize;
        match BRUSH.compare_exchange(0, b, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => b as HBRUSH,
            Err(existing) => {
                DeleteObject(b as _);
                existing as HBRUSH
            }
        }
    }
}

/// Logical units (96 dpi) to device pixels for the current system dpi.
fn scale() -> f32 {
    unsafe {
        let hdc = GetDC(null_mut());
        if hdc.is_null() {
            return 1.0;
        }
        let dpi = GetDeviceCaps(hdc, LOGPIXELSY);
        ReleaseDC(null_mut(), hdc);
        dpi as f32 / 96.0
    }
}

fn px(v: f32) -> i32 {
    (v * scale()).round() as i32
}

/// A control font: pixel size follows the system dpi so the layout the
/// operator sees matches the logical design at any zoom.
unsafe fn make_font(pt: i32, bold: bool) -> HFONT {
    let weight = if bold { FW_BOLD } else { FW_NORMAL };
    let height = -px(pt as f32 * 96.0 / 72.0);
    CreateFontW(
        height,
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        CLEARTYPE_QUALITY,
        DEFAULT_PITCH,
        wide("Microsoft YaHei UI").as_ptr(),
    )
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

fn set_status_kind(text: &str, kind: usize) {
    STATUS_KIND.store(kind, Ordering::Relaxed);
    let hwnd = STATUS_TEXT.load(Ordering::Relaxed) as HWND;
    if hwnd.is_null() {
        return;
    }
    unsafe {
        let text = wide(text);
        SetWindowTextW(hwnd, text.as_ptr());
    }
}

fn set_status(text: &str) {
    set_status_kind(text, 0)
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
        set_status_kind("密码不能为空", 2);
        return;
    }
    match crate::ipc::set_permanent_password(password) {
        Ok(()) => {
            PASSWORD_SET.store(true, Ordering::Relaxed);
            set_status_kind("密码已设置，远程连接请使用该密码", 1);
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
            set_status_kind(&format!("设置失败: {err}"), 2);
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
    set_status_kind("尚未设置永久密码，远程连接将无法通过密码认证。再点一次「关闭」可退出。", 3);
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
        WM_CTLCOLOREDIT => {
            // The input field: dark text on a plain white sheet.
            let hdc = wparam as *mut _;
            SetTextColor(hdc, RGB(0x1b, 0x1b, 0x1f));
            SetBkColor(hdc, RGB(0xff, 0xff, 0xff));
            white_brush() as LRESULT
        }
        WM_CTLCOLORSTATIC => {
            // Statics carry transparent backgrounds and per-control text
            // tones: the id in the brand blue, captions in grey, the status
            // line in whatever mood it is in.
            let hdc = wparam as *mut _;
            let ctl = lparam as isize;
            let text = if ctl == ID_VALUE_H.load(Ordering::Relaxed) {
                SetBkColor(hdc, RGB(0xff, 0xff, 0xff));
                RGB(0x00, 0x78, 0xd7)
            } else if ctl == STATUS_TEXT.load(Ordering::Relaxed) {
                match STATUS_KIND.load(Ordering::Relaxed) {
                    1 => RGB(0x0f, 0x82, 0x3c),
                    2 => RGB(0xc4, 0x2b, 0x1c),
                    3 => RGB(0xb0, 0x60, 0x00),
                    _ => RGB(0x5f, 0x66, 0x6e),
                }
            } else {
                RGB(0x77, 0x7d, 0x85)
            };
            SetTextColor(hdc, text);
            if ctl == ID_VALUE_H.load(Ordering::Relaxed) {
                white_brush() as LRESULT
            } else {
                SetBkMode(hdc, TRANSPARENT as i32);
                (GetSysColorBrush(COLOR_WINDOW) as HBRUSH) as LRESULT
            }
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
    // Logical geometry (96 dpi): margins, rows and control heights. Positions
    // come from the real client rectangle so everything is inside the frame at
    // any dpi.
    let mut rect = zeroed();
    GetClientRect(hwnd, &mut rect);
    let client_w = rect.right;
    let m = px(24.0); // left/right margin
    let content_w = client_w - 2 * m;

    let instance: HINSTANCE = GetModuleHandleW(null());
    let id = DEVICE_ID.get().map(|s| s.as_str()).unwrap_or("");
    let static_class = wide("STATIC");
    let button_class = wide("BUTTON");
    let edit_class = wide("EDIT");

    FONT_CAPTION.store(make_font(9, false) as isize, Ordering::Relaxed);
    FONT_BODY.store(make_font(11, false) as isize, Ordering::Relaxed);
    FONT_ID.store(make_font(22, true) as isize, Ordering::Relaxed);
    FONT_BUTTON.store(make_font(9, false) as isize, Ordering::Relaxed);

    let mut y = m;

    // -- section: the device id ---------------------------------------------
    let caption_id = CreateWindowExW(
        0,
        static_class.as_ptr(),
        wide("本机设备 ID").as_ptr(),
        WS_CHILD | WS_VISIBLE,
        m,
        y,
        content_w,
        px(18.0),
        hwnd,
        null_mut(),
        instance,
        null_mut(),
    );
    CAPTION1_H.store(caption_id as isize, Ordering::Relaxed);
    SendMessageW(caption_id, WM_SETFONT, FONT_CAPTION.load(Ordering::Relaxed) as usize, 1);

    y += px(22.0);
    let value = CreateWindowExW(
        0,
        static_class.as_ptr(),
        wide(id).as_ptr(),
        WS_CHILD | WS_VISIBLE | SS_CENTER | WS_BORDER,
        m,
        y,
        content_w,
        px(46.0),
        hwnd,
        null_mut(),
        instance,
        null_mut(),
    );
    ID_VALUE_H.store(value as isize, Ordering::Relaxed);
    SendMessageW(value, WM_SETFONT, FONT_ID.load(Ordering::Relaxed) as usize, 1);

    y += px(46.0) + px(8.0);
    let hint = CreateWindowExW(
        0,
        static_class.as_ptr(),
        wide("在控制端输入此 ID 即可连接本机").as_ptr(),
        WS_CHILD | WS_VISIBLE,
        m,
        y,
        content_w,
        px(18.0),
        hwnd,
        null_mut(),
        instance,
        null_mut(),
    );
    HINT_H.store(hint as isize, Ordering::Relaxed);
    SendMessageW(hint, WM_SETFONT, FONT_CAPTION.load(Ordering::Relaxed) as usize, 1);

    // -- section: the permanent password ------------------------------------
    y += px(30.0);
    let caption_pw = CreateWindowExW(
        0,
        static_class.as_ptr(),
        wide("永久密码 · 远程连接时使用").as_ptr(),
        WS_CHILD | WS_VISIBLE,
        m,
        y,
        content_w,
        px(18.0),
        hwnd,
        null_mut(),
        instance,
        null_mut(),
    );
    CAPTION2_H.store(caption_pw as isize, Ordering::Relaxed);
    SendMessageW(caption_pw, WM_SETFONT, FONT_CAPTION.load(Ordering::Relaxed) as usize, 1);

    y += px(22.0);
    let set_w = px(110.0);
    let edit = CreateWindowExW(
        WS_EX_CLIENTEDGE,
        edit_class.as_ptr(),
        wide("").as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_PASSWORD | ES_AUTOHSCROLL,
        m,
        y,
        content_w - set_w - px(8.0),
        px(28.0),
        hwnd,
        null_mut(),
        instance,
        null_mut(),
    );
    PASSWORD_EDIT.store(edit as isize, Ordering::Relaxed);
    SendMessageW(edit, WM_SETFONT, FONT_BODY.load(Ordering::Relaxed) as usize, 1);
    // Round dot instead of the default asterisk: same protection, calmer read.
    SendMessageW(edit, EM_SETPASSWORDCHAR as u32, 0x25cf as usize, 0);
    if !edit.is_null() {
        // The masked control does not hand out its text, so the edit control
        // is subclassed to be able to read what the operator typed.
        let original = SetWindowLongPtrW(edit, GWLP_WNDPROC, password_edit_proc as isize);
        PASSWORD_EDIT_PROC.store(original as isize, Ordering::Relaxed);
    }

    let set_btn = CreateWindowExW(
        0,
        button_class.as_ptr(),
        wide("设置密码").as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_DEFPUSHBUTTON,
        m + content_w - set_w,
        y,
        set_w,
        px(30.0),
        hwnd,
        CONTROL_ID_SET_PASSWORD as HMENU,
        instance,
        null_mut(),
    );
    SendMessageW(set_btn, WM_SETFONT, FONT_BUTTON.load(Ordering::Relaxed) as usize, 1);

    // -- status line and the buttons that end the flow ----------------------
    y += px(30.0) + px(6.0);
    let status = CreateWindowExW(
        0,
        static_class.as_ptr(),
        wide("").as_ptr(),
        WS_CHILD | WS_VISIBLE,
        m,
        y,
        content_w,
        px(34.0),
        hwnd,
        null_mut(),
        instance,
        null_mut(),
    );
    STATUS_TEXT.store(status as isize, Ordering::Relaxed);
    SendMessageW(status, WM_SETFONT, FONT_CAPTION.load(Ordering::Relaxed) as usize, 1);

    y += px(34.0) + px(12.0);
    let btn_w = px(150.0);
    let btn_h = px(32.0);
    let copy_btn = CreateWindowExW(
        0,
        button_class.as_ptr(),
        wide("复制 ID").as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
        m,
        y,
        btn_w,
        btn_h,
        hwnd,
        CONTROL_ID_COPY as HMENU,
        instance,
        null_mut(),
    );
    SendMessageW(copy_btn, WM_SETFONT, FONT_BUTTON.load(Ordering::Relaxed) as usize, 1);

    let close_btn = CreateWindowExW(
        0,
        button_class.as_ptr(),
        wide("关闭").as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
        m + content_w - btn_w,
        y,
        btn_w,
        btn_h,
        hwnd,
        CONTROL_ID_CLOSE as HMENU,
        instance,
        null_mut(),
    );
    SendMessageW(close_btn, WM_SETFONT, FONT_BUTTON.load(Ordering::Relaxed) as usize, 1);

    if password_is_set() {
        set_status_kind("已设置永久密码，可直接修改", 1);
    } else {
        set_status_kind("请设置永久密码，否则无法无人值守远程连接", 3);
    }
}

unsafe fn run_window() {
    let instance: HINSTANCE = GetModuleHandleW(null());
    // The process draws its one window itself; without awareness the system
    // blindly scales it up on high-dpi screens and the bitmaps go blurry.
    // Everything below then builds its layout on real pixel coordinates.
    SetProcessDPIAware();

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

    // Size the frame around the client area the layout was designed for.
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    let mut frame = RECT {
        left: 0,
        top: 0,
        right: px(400.0),
        bottom: px(302.0),
    };
    AdjustWindowRect(&mut frame, style, 0);
    let title = wide(&format!("{} - 设备 ID", crate::get_display_app_name()));
    let hwnd = CreateWindowExW(
        0,
        class_name.as_ptr(),
        title.as_ptr(),
        style,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        frame.right - frame.left,
        frame.bottom - frame.top,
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
