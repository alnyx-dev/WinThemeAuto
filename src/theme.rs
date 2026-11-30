use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows_sys::core::w;
use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, PostMessageW, SendMessageTimeoutW, SystemParametersInfoW,
    SMTO_ABORTIFHUNG, SMTO_BLOCK, SMTO_ERRORONEXIT, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE,
    SPI_SETDESKWALLPAPER, WM_SETTINGCHANGE, WM_THEMECHANGED,
};
use winreg::{enums::*, RegKey};

const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Theme {
    Light,
    Dark,
}

impl Theme {
    pub fn toggled(self) -> Self {
        match self {
            Theme::Light => Theme::Dark,
            Theme::Dark => Theme::Light,
        }
    }

    fn reg_value(self) -> u32 {
        match self {
            Theme::Light => 1,
            Theme::Dark => 0,
        }
    }
}

pub fn current_pair() -> (Theme, Theme) {
    let (apps, sys) = try_current_pair();
    (apps.unwrap_or(Theme::Light), sys.unwrap_or(Theme::Light))
}

pub fn try_current_pair() -> (Option<Theme>, Option<Theme>) {
    let key = RegKey::predef(HKEY_CURRENT_USER).open_subkey(KEY).ok();
    let get = |name: &str| {
        key.as_ref()
            .and_then(|k| k.get_value::<u32, _>(name).ok())
            .map(theme_from_value)
    };
    (get("AppsUseLightTheme"), get("SystemUsesLightTheme"))
}

fn theme_from_value(v: u32) -> Theme {
    if v == 0 {
        Theme::Dark
    } else {
        Theme::Light
    }
}

pub fn current() -> Theme {
    current_pair().0
}

pub fn current_system() -> Theme {
    current_pair().1
}

pub fn effective_current(apps: bool, system: bool) -> Theme {
    if system && !apps {
        current_system()
    } else {
        current()
    }
}

pub fn display_theme(
    apps_theme: Theme,
    sys_theme: Theme,
    change_apps: bool,
    change_system: bool,
) -> Theme {
    if change_apps {
        apps_theme
    } else if change_system {
        sys_theme
    } else {
        apps_theme
    }
}

pub fn apply(theme: Theme, apps: bool, system: bool) -> Result<()> {
    if write_theme(theme, apps, system)? {
        notify_updated();
    }
    Ok(())
}

pub fn apply_standalone(theme: Theme, apps: bool, system: bool) -> Result<()> {
    if write_theme(theme, apps, system)? {
        // This CLI process may exit before a background sender can run.
        refresh_windows();
    }
    Ok(())
}

fn write_theme(theme: Theme, apps: bool, system: bool) -> Result<bool> {
    if !apps && !system {
        return Ok(false);
    }
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(KEY)?;
    let v = theme.reg_value();
    if apps {
        key.set_value("AppsUseLightTheme", &v)?;
    }
    if system {
        key.set_value("SystemUsesLightTheme", &v)?;
    }
    Ok(true)
}

pub fn notify_updated() {
    use std::{
        sync::{mpsc, OnceLock},
        time::Duration,
    };
    static NOTIFY: OnceLock<mpsc::SyncSender<()>> = OnceLock::new();

    let notifier = NOTIFY.get_or_init(|| {
        let (send, receive) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            while receive.recv().is_ok() {
                loop {
                    refresh_windows();
                    match receive.recv_timeout(Duration::from_millis(200)) {
                        // A new change supersedes the retry. Notify immediately.
                        Ok(()) => continue,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            refresh_windows();
                            break;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
            }
        });
        send
    });
    let _ = notifier.try_send(());
}

pub fn set_wallpaper(path: &Path) -> Result<()> {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_SETDESKWALLPAPER,
            0,
            wide.as_ptr() as *const _ as *mut _,
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        )
    };
    if ok == 0 {
        bail!("SystemParametersInfoW failed for {}", path.display());
    }
    Ok(())
}

fn refresh_windows() {
    #[derive(Default)]
    struct Windows {
        taskbars: Vec<HWND>,
        other: Vec<HWND>,
    }

    unsafe extern "system" fn collect_window(hwnd: HWND, data: LPARAM) -> i32 {
        let windows = unsafe { &mut *(data as *mut Windows) };
        let mut class = [0u16; 64];
        let len = unsafe { GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32) };
        let name = &class[..len.max(0) as usize];
        if is_taskbar(name) {
            windows.taskbars.push(hwnd);
        } else {
            windows.other.push(hwnd);
        }
        1
    }

    let mut windows = Windows::default();
    unsafe { EnumWindows(Some(collect_window), &mut windows as *mut Windows as LPARAM) };
    for hwnd in windows.taskbars.into_iter().chain(windows.other) {
        // Let this window process the color change before it rebuilds its theme resources.
        // A busy or unresponsive window is retried on the next pass.
        let delivered = unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_SETTINGCHANGE,
                0,
                w!("ImmersiveColorSet") as LPARAM,
                SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
                100,
                std::ptr::null_mut(),
            )
        };
        if delivered != 0 {
            unsafe { PostMessageW(hwnd, WM_THEMECHANGED, 0, 0) };
        }
    }
}

fn is_taskbar(class: &[u16]) -> bool {
    ["Shell_TrayWnd", "Shell_SecondaryTrayWnd"]
        .iter()
        .any(|name| class.iter().copied().eq(name.encode_utf16()))
}

#[cfg(test)]
mod tests {
    use super::is_taskbar;

    #[test]
    fn recognizes_primary_and_secondary_taskbars() {
        for class in ["Shell_TrayWnd", "Shell_SecondaryTrayWnd"] {
            assert!(is_taskbar(&class.encode_utf16().collect::<Vec<_>>()));
        }
        assert!(!is_taskbar(
            &"Windows.UI.Core.CoreWindow"
                .encode_utf16()
                .collect::<Vec<_>>()
        ));
    }
}
