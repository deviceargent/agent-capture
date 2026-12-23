use anyhow::Result;
use serde::Serialize;
use std::ffi::OsString;
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT, TRUE};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetLastActivePopup, GetWindowLongW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, GA_ROOTOWNER, GWL_EXSTYLE, GWL_STYLE,
    WS_CHILD, WS_EX_TOOLWINDOW,
};

#[derive(Debug, Clone, Serialize)]
pub struct WindowTarget {
    pub hwnd: isize,
    pub pid: u32,
    pub process_name: String,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub minimized: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct MonitorTarget {
    pub hmonitor: isize,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub primary: bool,
}

/// Enumera todas las ventanas reales y capturables filtrando ventanas cloaked,
/// tool windows, procesos UWP suspendidos y ventanas sin dimensiones.
pub fn enumerate_capturable_windows() -> Result<Vec<WindowTarget>> {
    let mut results: Vec<WindowTarget> = Vec::new();
    let ptr = &mut results as *mut Vec<WindowTarget>;

    unsafe {
        EnumWindows(Some(enum_windows_proc), LPARAM(ptr as isize))?;
    }

    Ok(results)
}

/// Enumera los monitores activos con su handle HMONITOR listo para WGC.
pub fn enumerate_monitors() -> Result<Vec<MonitorTarget>> {
    let mut monitors: Vec<MonitorTarget> = Vec::new();
    let ptr = &mut monitors as *mut Vec<MonitorTarget>;

    unsafe {
        let _ = EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(enum_monitors_proc),
            LPARAM(ptr as isize),
        );
    }

    Ok(monitors)
}

unsafe extern "system" fn enum_monitors_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let list = &mut *(lparam.0 as *mut Vec<MonitorTarget>);
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;

    if GetMonitorInfoW(hmonitor, &mut info as *mut MONITORINFOEXW as *mut _).as_bool() {
        let rc = info.monitorInfo.rcMonitor;
        let len = info.szDevice.iter().position(|&c| c == 0).unwrap_or(info.szDevice.len());
        let name = OsString::from_wide(&info.szDevice[..len])
            .to_string_lossy()
            .into_owned();

        list.push(MonitorTarget {
            hmonitor: hmonitor.0 as isize,
            name,
            x: rc.left,
            y: rc.top,
            width: rc.right - rc.left,
            height: rc.bottom - rc.top,
            primary: (info.monitorInfo.dwFlags & 1) != 0,
        });
    }

    TRUE
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let list = &mut *(lparam.0 as *mut Vec<WindowTarget>);

    // 1. Debe ser visible
    if !IsWindowVisible(hwnd).as_bool() {
        return TRUE;
    }

    // 2. Descartar ventanas hijas o tool windows flotantes
    let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
    let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
    if (style & WS_CHILD.0) != 0 || (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
        return TRUE;
    }

    // 3. Verificar cadena Alt-Tab (evita ventanas fantasma del sistema)
    if !is_alt_tab_window(hwnd) {
        return TRUE;
    }

    // 4. Descartar ventanas cloaked (otros escritorios virtuales o apps UWP suspendidas)
    let mut cloaked: u32 = 0;
    let hr = DwmGetWindowAttribute(
        hwnd,
        DWMWA_CLOAKED,
        &mut cloaked as *mut u32 as *mut _,
        size_of::<u32>() as u32,
    );
    if hr.is_ok() && cloaked != 0 {
        return TRUE;
    }

    // 5. Obtener titulo
    let mut title_buf = [0u16; 512];
    let title_len = GetWindowTextW(hwnd, &mut title_buf);
    if title_len == 0 {
        return TRUE;
    }
    let title = OsString::from_wide(&title_buf[..title_len as usize])
        .to_string_lossy()
        .into_owned();

    // 6. Obtener dimensiones reales (sin sombras invisibles de DWM)
    let minimized = IsIconic(hwnd).as_bool();
    let mut rect = RECT::default();
    if DwmGetWindowAttribute(
        hwnd,
        DWMWA_EXTENDED_FRAME_BOUNDS,
        &mut rect as *mut RECT as *mut _,
        size_of::<RECT>() as u32,
    )
    .is_err()
    {
        let _ = GetWindowRect(hwnd, &mut rect);
    }

    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if !minimized && (width <= 0 || height <= 0) {
        return TRUE;
    }

    // 7. Obtener PID y nombre del ejecutable
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    let process_name = get_process_name(pid).unwrap_or_else(|| "unknown".into());

    list.push(WindowTarget {
        hwnd: hwnd.0 as isize,
        pid,
        process_name,
        title,
        x: rect.left,
        y: rect.top,
        width,
        height,
        minimized,
    });

    TRUE
}

unsafe fn is_alt_tab_window(hwnd: HWND) -> bool {
    let mut walk = GetAncestor(hwnd, GA_ROOTOWNER);
    let mut last = HWND::default();
    while walk != last {
        last = walk;
        walk = GetLastActivePopup(walk);
        if IsWindowVisible(walk).as_bool() {
            break;
        }
    }
    walk == hwnd
}

unsafe fn get_process_name(pid: u32) -> Option<String> {
    let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let mut buf = [0u16; 1024];
    let mut size = buf.len() as u32;
    let ok = QueryFullProcessImageNameW(
        handle,
        PROCESS_NAME_WIN32,
        windows::core::PWSTR(buf.as_mut_ptr()),
        &mut size,
    )
    .is_ok();
    let _ = windows::Win32::Foundation::CloseHandle(handle);

    if !ok || size == 0 {
        return None;
    }

    let full_path = OsString::from_wide(&buf[..size as usize]).to_string_lossy().into_owned();
    full_path.rsplit('\\').next().map(|s| s.to_string())
}
