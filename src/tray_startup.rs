use anyhow::{anyhow, Result};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const EMBEDDED_ICO: &[u8] = include_bytes!("../ui/assets/icon.ico");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Show,
    Quit,
}

pub struct TrayController {
    _tray: TrayIcon,
    show_id: MenuId,
    quit_id: MenuId,
}

impl TrayController {
    pub fn new() -> Result<Self> {
        let menu = Menu::new();
        let show_item = MenuItem::new("Show VeloFTP", true, None);
        let quit_item = MenuItem::new("Quit VeloFTP", true, None);
        let show_id = show_item.id().clone();
        let quit_id = quit_item.id().clone();
        menu.append(&show_item)?;
        menu.append(&quit_item)?;

        let icon = load_embedded_tray_icon()?;
        let tray = TrayIconBuilder::new()
            .with_tooltip("VeloFTP")
            .with_icon(icon)
            .with_menu(Box::new(menu))
            .build()?;

        Ok(Self {
            _tray: tray,
            show_id,
            quit_id,
        })
    }

    pub fn poll_action(&self) -> Option<TrayAction> {
        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if ev.id == self.quit_id {
                return Some(TrayAction::Quit);
            }
            if ev.id == self.show_id {
                return Some(TrayAction::Show);
            }
        }

        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            match ev {
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
                | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                } => {
                    return Some(TrayAction::Show);
                }
                _ => {}
            }
        }
        None
    }
}

pub fn load_embedded_slint_icon() -> slint::Image {
    if let Ok(img) = image::load_from_memory_with_format(EMBEDDED_ICO, image::ImageFormat::Ico) {
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
            rgba.as_raw(),
            w,
            h,
        );
        return slint::Image::from_rgba8(buf);
    }
    slint::Image::default()
}

fn load_embedded_tray_icon() -> Result<Icon> {
    if let Ok(img) = image::load_from_memory_with_format(EMBEDDED_ICO, image::ImageFormat::Ico) {
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        if let Ok(icon) = Icon::from_rgba(rgba.into_raw(), w, h) {
            return Ok(icon);
        }
    }
    // Safe 16x16 solid emerald fallback
    let mut fallback = Vec::with_capacity(16 * 16 * 4);
    for _ in 0..(16 * 16) {
        fallback.extend_from_slice(&[0x22, 0xC5, 0x5E, 0xFF]);
    }
    Icon::from_rgba(fallback, 16, 16).map_err(|e| anyhow!("Tray icon fallback error: {e}"))
}

#[cfg(target_os = "windows")]
pub fn set_windows_startup(enabled: bool) -> Result<()> {
    use std::ffi::c_void;

    type Hkey = *mut c_void;
    const HKEY_CURRENT_USER: Hkey = 0x8000_0001usize as Hkey;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_SZ: u32 = 1;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_FILE_NOT_FOUND: i32 = 2;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            hkey: Hkey,
            sub_key: *const u16,
            options: u32,
            sam_desired: u32,
            phk_result: *mut Hkey,
        ) -> i32;
        fn RegSetValueExW(
            hkey: Hkey,
            value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegDeleteValueW(hkey: Hkey, value_name: *const u16) -> i32;
        fn RegCloseKey(hkey: Hkey) -> i32;
    }

    let sub_key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Run\0"
        .encode_utf16()
        .collect();
    let value_name: Vec<u16> = "VeloFTP\0".encode_utf16().collect();

    let mut hkey: Hkey = std::ptr::null_mut();
    let open_res = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            sub_key.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        )
    };
    if open_res != ERROR_SUCCESS {
        return Err(anyhow!("Failed to open Windows Run key (code {open_res})"));
    }

    let res = if enabled {
        let exe = std::env::current_exe()?;
        let cmd_str = format!("\"{}\"\0", exe.display());
        let wide: Vec<u16> = cmd_str.encode_utf16().collect();
        let byte_len = (wide.len() * 2) as u32;
        let code = unsafe {
            RegSetValueExW(
                hkey,
                value_name.as_ptr(),
                0,
                REG_SZ,
                wide.as_ptr() as *const u8,
                byte_len,
            )
        };
        if code == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(anyhow!("Failed to write startup entry (code {code})"))
        }
    } else {
        let code = unsafe { RegDeleteValueW(hkey, value_name.as_ptr()) };
        if code == ERROR_SUCCESS || code == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(anyhow!("Failed to remove startup entry (code {code})"))
        }
    };

    unsafe {
        RegCloseKey(hkey);
    }
    res
}

#[cfg(not(target_os = "windows"))]
pub fn set_windows_startup(_enabled: bool) -> Result<()> {
    Ok(())
}

/// Triggers native Windows titlebar drag (HTCAPTION = 2) or edge resize (HTRIGHT = 11, HTBOTTOM = 15, HTBOTTOMRIGHT = 17)
/// so the frameless window supports Windows Aero Snap and smooth resizing.
#[cfg(target_os = "windows")]
pub fn start_native_nc_action(hit_test: usize) {
    use std::ffi::c_void;
    const WM_NCLBUTTONDOWN: u32 = 0x00A1;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetForegroundWindow() -> *mut c_void;
        fn FindWindowW(class_name: *const u16, window_name: *const u16) -> *mut c_void;
        fn GetWindowThreadProcessId(hwnd: *mut c_void, process_id: *mut u32) -> u32;
        fn ReleaseCapture() -> i32;
        fn PostMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> i32;
    }

    unsafe {
        let mut hwnd = GetForegroundWindow();
        let mut pid: u32 = 0;
        if !hwnd.is_null() {
            GetWindowThreadProcessId(hwnd, &mut pid as *mut u32);
        }
        if hwnd.is_null() || pid != std::process::id() {
            let title: Vec<u16> = "VeloFTP\0".encode_utf16().collect();
            hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
        }
        if !hwnd.is_null() {
            ReleaseCapture();
            // Must use PostMessageW (async) — SendMessageW synchronously re-enters WndProc
            // while winit is dispatching WM_LBUTTONDOWN, which deadlocks the UI thread.
            PostMessageW(hwnd, WM_NCLBUTTONDOWN, hit_test, 0);
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub fn start_native_nc_action(_hit_test: usize) {}
