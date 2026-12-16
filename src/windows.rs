use qck::{Action, Context, Runtime};
use std::{
    collections::HashMap,
    ffi::c_void,
    fs::OpenOptions,
    mem::{size_of, zeroed},
    os::windows::{ffi::OsStrExt, io::IntoRawHandle},
    path::PathBuf,
    ptr::null_mut,
    sync::atomic::{AtomicBool, Ordering},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::*, Gdi::*},
    System::{Console::*, SystemInformation::GetLocalTime, Threading::*},
    UI::{HiDpi::*, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
};

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
pub(crate) fn last_error(action: &str) -> String {
    format!("{action}: {}", std::io::Error::last_os_error())
}

/// True when Qck runs without a console or redirected stderr (the normal case).
static BACKGROUND: AtomicBool = AtomicBool::new(false);

fn missing(std_handle: STD_HANDLE) -> bool {
    let handle = unsafe { GetStdHandle(std_handle) };
    handle.is_null() || handle == INVALID_HANDLE_VALUE
}

/// Qck is a GUI-subsystem program: it starts without a console, and without
/// standard handles unless the launcher redirected them. `check` prints to the
/// terminal that launched it. The shortcut app appends its log to
/// %LOCALAPPDATA%\qck\qck.log instead: a console blocks writers while the user
/// has text selected in it, which would stall the action worker.
pub fn init_output(check: bool) {
    if check {
        if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0 {
            for std_handle in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                if missing(std_handle)
                    && let Ok(console) = OpenOptions::new().write(true).open("CONOUT$")
                {
                    unsafe { SetStdHandle(std_handle, console.into_raw_handle() as HANDLE) };
                }
            }
        }
        return;
    }
    if !missing(STD_ERROR_HANDLE) {
        return; // Redirected by the launcher; keep writing there.
    }
    BACKGROUND.store(true, Ordering::Relaxed);
    let Some(directory) = std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("qck"))
    else {
        return;
    };
    let path = directory.join("qck.log");
    let _ = std::fs::create_dir_all(&directory);
    // Start over rather than grow without bound.
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 1 << 20) {
        let _ = std::fs::remove_file(&path);
    }
    let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    // std looks the handle up on every write, so each eprintln! lands in the file.
    unsafe { SetStdHandle(STD_ERROR_HANDLE, file.into_raw_handle() as HANDLE) };
    let mut now: SYSTEMTIME = unsafe { zeroed() };
    unsafe { GetLocalTime(&mut now) };
    eprintln!(
        "qck: started {:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond
    );
}

/// A background app that fails to start would otherwise fail silently.
pub fn report_fatal(error: &str) {
    eprintln!("qck: {error}");
    if BACKGROUND.load(Ordering::Relaxed) {
        let text = wide(&format!(
            "Qck could not start, so no shortcuts are active.\n\n{error}"
        ));
        unsafe {
            MessageBoxW(
                null_mut(),
                text.as_ptr(),
                wide("Qck").as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

struct Registrations(Vec<i32>);
impl Drop for Registrations {
    fn drop(&mut self) {
        for id in &self.0 {
            unsafe {
                UnregisterHotKey(null_mut(), *id);
            }
        }
    }
}

pub fn run(path: Option<&str>) -> Result<(), String> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let config = qck::config_path::resolve(path)?;
    let source = std::fs::read_to_string(&config)
        .map_err(|e| format!("Cannot read config {}: {e}", config.display()))?;
    let mut backend = Backend {
        apps: crate::windows_launch::AppResolver::start(),
        ..Backend::default()
    };
    let runtime = Runtime::start(source, "windows".into(), move |action| {
        backend.perform(action)
    })?;
    let _taskbar = crate::windows_taskbar::start(runtime.hide_taskbar);
    let mut registrations = Registrations(Vec::new());
    for binding in &runtime.bindings {
        let mut mods = MOD_NOREPEAT;
        for modifier in &binding.modifiers {
            mods |= match modifier.as_str() {
                "ctrl" => MOD_CONTROL,
                "alt" => MOD_ALT,
                "shift" => MOD_SHIFT,
                "win" => MOD_WIN,
                _ => return Err("Unknown modifier".into()),
            };
        }
        let key = match binding.key.as_str() {
            "comma" => VK_OEM_COMMA as u32,
            "space" => VK_SPACE as u32,
            "escape" => VK_ESCAPE as u32,
            "return" => VK_RETURN as u32,
            "tab" => VK_TAB as u32,
            other => other.to_ascii_uppercase().as_bytes()[0] as u32,
        };
        if unsafe { RegisterHotKey(null_mut(), binding.id as i32, mods, key) } == 0 {
            return Err(last_error(&format!(
                "Cannot register {}+{}; quit Keyhac or change config",
                binding.modifiers.join("+"),
                binding.key
            )));
        }
        registrations.0.push(binding.id as i32);
    }
    eprintln!(
        "qck: ready with {} shortcuts. Config: {}.",
        registrations.0.len(),
        config.display()
    );
    unsafe {
        let mut message: MSG = zeroed();
        loop {
            let result = GetMessageW(&mut message, null_mut(), 0, 0);
            if result == -1 {
                return Err(last_error("GetMessage"));
            }
            if result == 0 {
                break;
            }
            if message.message == WM_HOTKEY {
                let window = GetForegroundWindow();
                let mut pid = 0;
                GetWindowThreadProcessId(window, &mut pid);
                // Only a nonblocking queue write. No scripts or window enumeration here.
                runtime.dispatch(
                    message.wParam as u32,
                    Context {
                        pid,
                        window: window as usize as u64,
                    },
                );
            }
        }
    }
    Ok(())
}

unsafe extern "system" fn collect(window: HWND, parameter: LPARAM) -> i32 {
    unsafe {
        if IsWindowVisible(window) == 0
            || !GetWindow(window, GW_OWNER).is_null()
            || GetWindowLongPtrW(window, GWL_EXSTYLE) & WS_EX_TOOLWINDOW as isize != 0
        {
            return 1;
        }
        let mut cloaked: u32 = 0;
        DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED as u32,
            &mut cloaked as *mut _ as *mut c_void,
            size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return 1;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(window, &mut pid);
        let windows = &mut *(parameter as *mut Vec<(usize, u32)>);
        windows.push((window as usize, pid));
    }
    1
}
fn windows() -> Result<Vec<(usize, u32)>, String> {
    let mut result = Vec::new();
    if unsafe { EnumWindows(Some(collect), &mut result as *mut _ as LPARAM) } == 0 {
        return Err(last_error("EnumWindows"));
    }
    Ok(result)
}
pub(crate) fn process_path(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buffer = vec![0u16; 32768];
        let mut length = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut length);
        CloseHandle(handle);
        if ok == 0 {
            None
        } else {
            Some(String::from_utf16_lossy(&buffer[..length as usize]))
        }
    }
}
fn activate(window: HWND) -> Result<(), String> {
    unsafe {
        if IsIconic(window) != 0 {
            ShowWindowAsync(window, SW_RESTORE);
        }
        if SetForegroundWindow(window) == 0 {
            return Err(
                "Windows refused window activation (foreground restrictions or elevated target)"
                    .into(),
            );
        }
    }
    Ok(())
}
#[derive(Default)]
struct Backend {
    orders: HashMap<u32, Vec<usize>>,
    apps: crate::windows_launch::AppResolver,
}
impl Backend {
    fn perform(&mut self, action: Action) -> Result<(), String> {
        if action.kind == "app" {
            let desired = action.value.to_lowercase();
            let full_path = desired.contains('\\') || desired.contains('/');
            for (window, pid) in windows()? {
                if let Some(path) = process_path(pid) {
                    let name = if full_path {
                        path.as_str()
                    } else {
                        path.rsplit('\\').next().unwrap_or(&path)
                    };
                    if name.eq_ignore_ascii_case(&desired) {
                        return activate(window as HWND);
                    }
                }
            }
            let operation = wide("open");
            return self.apps.launch(&action.value, |path| {
                let target: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
                unsafe {
                    ShellExecuteW(
                        null_mut(),
                        operation.as_ptr(),
                        target.as_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        SW_SHOWNORMAL,
                    ) as isize
                }
            });
        }
        let window = action.context.window as usize as HWND;
        unsafe {
            if window.is_null() || IsWindow(window) == 0 {
                return Err("The original focused window no longer exists".into());
            }
            let mut pid = 0;
            GetWindowThreadProcessId(window, &mut pid);
            if pid != action.context.pid || GetForegroundWindow() != window {
                return Err("Focus changed before action; skipped".into());
            }
        }
        match action.kind.as_str() {
            "snap" => snap(window, &action.value),
            "cycle" => {
                let pid = action.context.pid;
                let live: Vec<_> = windows()?
                    .into_iter()
                    .filter(|(_, p)| *p == pid)
                    .map(|(w, _)| w)
                    .collect();
                if live.is_empty() {
                    return Err("No standard windows for the focused application".into());
                }
                if self.orders.len() > 64 {
                    self.orders.clear();
                }
                let order = self.orders.entry(pid).or_default();
                order.retain(|w| live.contains(w));
                for w in live {
                    if !order.contains(&w) {
                        order.push(w);
                    }
                }
                let index = order.iter().position(|w| *w == window as usize);
                if index.is_none() {
                    eprintln!("qck: focused window absent from cycle; selecting first window");
                }
                activate(order[index.map(|i| (i + 1) % order.len()).unwrap_or(0)] as HWND)
            }
            _ => Err("Unknown action".into()),
        }
    }
}
fn snap(window: HWND, direction: &str) -> Result<(), String> {
    unsafe {
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
        let mut info: MONITORINFO = zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return Err(last_error("Monitor work area"));
        }
        let area = info.rcWork;
        let width = area.right - area.left;
        let (x, w) = match direction {
            "left" => (area.left, width / 2),
            "right" => (area.left + width / 2, width - width / 2),
            _ => (area.left, width),
        };
        // Visible DWM frame excludes the resize borders. Preserve those outside the work area.
        let mut rect: RECT = zeroed();
        let mut frame: RECT = zeroed();
        let mut margins = (0, 0, 0, 0);
        if IsZoomed(window) == 0
            && GetWindowRect(window, &mut rect) != 0
            && DwmGetWindowAttribute(
                window,
                DWMWA_EXTENDED_FRAME_BOUNDS as u32,
                &mut frame as *mut _ as *mut c_void,
                size_of::<RECT>() as u32,
            ) == 0
        {
            margins = (
                frame.left - rect.left,
                frame.top - rect.top,
                rect.right - frame.right,
                rect.bottom - frame.bottom,
            );
        }
        if IsZoomed(window) != 0 || IsIconic(window) != 0 {
            ShowWindowAsync(window, SW_RESTORE);
        }
        if SetWindowPos(
            window,
            null_mut(),
            x - margins.0,
            area.top - margins.1,
            w + margins.0 + margins.2,
            area.bottom - area.top + margins.1 + margins.3,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        ) == 0
        {
            return Err(last_error("SetWindowPos"));
        }
    }
    Ok(())
}
