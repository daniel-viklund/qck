//! Optional: keep every taskbar hidden except while Start, Search, or the taskbar
//! itself has focus. Qck does not watch the Windows key. It reacts to the shell's
//! foreground-window notifications (an out-of-context WinEvent hook, not an
//! input hook), so ordinary typing still never enters Qck.
use crate::windows::{process_path, wide};
use std::{
    mem::{size_of, zeroed},
    ptr::{null, null_mut},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use windows_sys::Win32::{
    Foundation::*,
    UI::{Accessibility::*, Shell::*, WindowsAndMessaging::*},
};

const TASKBAR_CLASSES: [&str; 2] = ["Shell_TrayWnd", "Shell_SecondaryTrayWnd"];
/// Processes whose windows count as Start (tune here if a Windows update moves them).
const SHELL_PROCESSES: [&str; 4] = [
    "startmenuexperiencehost.exe",
    "searchhost.exe",
    "searchapp.exe",
    "shellexperiencehost.exe",
];
/// explorer.exe also runs File Explorer windows, so only these classes count there.
const EXPLORER_SHELL_CLASSES: [&str; 5] = [
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "NotifyIconOverflowWindow",
    "TopLevelWindowForOverflowXamlIsland",
    "Xaml_WindowedPopupClass",
];

/// Whether the taskbars should be visible right now.
static VISIBLE: AtomicBool = AtomicBool::new(true);
/// The auto-hide state from before Qck changed it, restored on exit.
static PREVIOUS_STATE: Mutex<Option<u32>> = Mutex::new(None);

fn taskbars() -> Vec<HWND> {
    let mut found = Vec::new();
    for class in TASKBAR_CLASSES {
        let class = wide(class);
        let mut window = null_mut();
        loop {
            window = unsafe { FindWindowExW(null_mut(), window, class.as_ptr(), null()) };
            if window.is_null() {
                break;
            }
            found.push(window);
        }
    }
    found
}

fn set_visible(visible: bool) {
    VISIBLE.store(visible, Ordering::Relaxed);
    for window in taskbars() {
        unsafe { ShowWindow(window, if visible { SW_SHOWNA } else { SW_HIDE }) };
    }
}

fn appbar(message: u32, state: u32) -> u32 {
    let mut data: APPBARDATA = unsafe { zeroed() };
    data.cbSize = size_of::<APPBARDATA>() as u32;
    data.hWnd = taskbars().first().copied().unwrap_or(null_mut());
    data.lParam = state as LPARAM;
    unsafe { SHAppBarMessage(message, &mut data) as u32 }
}

/// Shows the taskbars and puts back the user's auto-hide setting. Safe to call
/// more than once and from any thread.
pub fn restore() {
    set_visible(true);
    if let Some(state) = PREVIOUS_STATE.lock().ok().and_then(|mut s| s.take()) {
        appbar(ABM_SETSTATE, state);
    }
}

fn class_name(window: HWND) -> String {
    let mut buffer = [0u16; 256];
    let length = unsafe { GetClassNameW(window, buffer.as_mut_ptr(), buffer.len() as i32) };
    String::from_utf16_lossy(&buffer[..length.max(0) as usize])
}

fn is_shell_surface(window: HWND) -> bool {
    if window.is_null() {
        return false;
    }
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    let Some(path) = process_path(pid) else {
        return false;
    };
    let name = path.rsplit('\\').next().unwrap_or(&path).to_lowercase();
    if name == "explorer.exe" {
        return EXPLORER_SHELL_CLASSES.contains(&class_name(window).as_str());
    }
    SHELL_PROCESSES.contains(&name.as_str())
}

unsafe extern "system" fn on_foreground(
    _: HWINEVENTHOOK,
    _: u32,
    window: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    let visible = is_shell_surface(window);
    if visible != VISIBLE.load(Ordering::Relaxed) {
        set_visible(visible);
    }
}

/// Windows re-shows the taskbar on its own (flashing buttons, explorer restart).
unsafe extern "system" fn on_show(
    _: HWINEVENTHOOK,
    _: u32,
    window: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    if object != OBJID_WINDOW
        || child != CHILDID_SELF as i32
        || VISIBLE.load(Ordering::Relaxed)
        || !TASKBAR_CLASSES.contains(&class_name(window).as_str())
    {
        return;
    }
    unsafe { ShowWindow(window, SW_HIDE) };
}

static TASKBAR_CREATED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        // `taskkill /im qck.exe` (without /f) closes Qck through here.
        WM_CLOSE => {
            restore();
            eprintln!("qck: closed; taskbars restored");
            std::process::exit(0);
        }
        WM_ENDSESSION if wparam != 0 => {
            restore();
            0
        }
        _ if message != 0 && message == TASKBAR_CREATED.load(Ordering::Relaxed) => {
            eprintln!("qck: Explorer restarted; hiding taskbars again");
            let state = appbar(ABM_GETSTATE, 0);
            appbar(ABM_SETSTATE, state | ABS_AUTOHIDE);
            set_visible(is_shell_surface(unsafe { GetForegroundWindow() }));
            0
        }
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

fn run_thread() -> Result<(), String> {
    unsafe {
        TASKBAR_CREATED.store(
            RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
            Ordering::Relaxed,
        );
        let class = wide("QckTaskbar");
        let mut wc: WNDCLASSW = zeroed();
        wc.lpfnWndProc = Some(window_proc);
        wc.lpszClassName = class.as_ptr();
        if RegisterClassW(&wc) == 0 {
            return Err(crate::windows::last_error("RegisterClass"));
        }
        // A hidden top-level window (not message-only) so it receives the
        // TaskbarCreated broadcast and taskkill's WM_CLOSE.
        let window = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.as_ptr(),
            wide("Qck").as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            null(),
        );
        if window.is_null() {
            return Err(crate::windows::last_error("CreateWindow"));
        }
        for (event, callback) in [
            (
                EVENT_SYSTEM_FOREGROUND,
                on_foreground as unsafe extern "system" fn(_, _, _, _, _, _, _),
            ),
            (EVENT_OBJECT_SHOW, on_show),
        ] {
            let hook = SetWinEventHook(
                event,
                event,
                null_mut(),
                Some(callback),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            );
            if hook.is_null() {
                return Err(format!("SetWinEventHook({event:#x}) failed"));
            }
        }
        set_visible(is_shell_surface(GetForegroundWindow()));
        let mut message: MSG = zeroed();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    Ok(())
}

/// Restores the taskbars when Qck's main loop ends.
pub struct Guard;
impl Drop for Guard {
    fn drop(&mut self) {
        restore();
    }
}

/// Always shows the taskbars first, so a forced kill of an earlier Qck that hid
/// them is undone even when the option is now off.
pub fn start(hide: bool) -> Guard {
    set_visible(true);
    if !hide {
        return Guard;
    }
    let state = appbar(ABM_GETSTATE, 0);
    if let Ok(mut previous) = PREVIOUS_STATE.lock() {
        *previous = Some(state);
    }
    // Auto-hide makes the work area cover the whole screen while the bar is hidden.
    appbar(ABM_SETSTATE, state | ABS_AUTOHIDE);
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        default_hook(info);
    }));
    let spawned = std::thread::Builder::new()
        .name("qck-taskbar".into())
        .spawn(|| {
            if let Err(error) = run_thread() {
                eprintln!("qck: cannot hide taskbars: {error}");
                restore();
            }
        });
    if let Err(error) = spawned {
        eprintln!("qck: cannot hide taskbars: {error}");
        restore();
    }
    Guard
}
