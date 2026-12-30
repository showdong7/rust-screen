//! Starting with Windows: one value under the current user's Run key. The registry is
//! the only record, so what Windows does and what the checkbox shows cannot differ.
use std::{
    ffi::c_void,
    path::Path,
    ptr::null_mut,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HWND, LPARAM, LRESULT, WPARAM},
    System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW,
        RegGetValueW, RegSetKeyValueW,
    },
    UI::{
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            GWL_STYLE, STYLESTRUCT, SWP_NOACTIVATE, SWP_NOZORDER, SWP_SHOWWINDOW, WINDOWPOS,
            WM_NCDESTROY, WM_STYLECHANGING, WM_WINDOWPOSCHANGING, WS_VISIBLE,
        },
    },
};

use crate::platform::wide;

/// Starts hidden in the notification area.
pub const TRAY_ARGUMENT: &str = "--tray";
const VALUE: &str = "RustScreen";
const KEYS: Keys = Keys {
    run: r"Software\Microsoft\Windows\CurrentVersion\Run",
    approved: r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run",
};

#[derive(Debug, PartialEq, Eq)]
pub enum State {
    Off,
    On,
    /// Another copy of the program starts instead; holds its command line.
    OtherCopy(String),
    /// Registered, but switched off in Task Manager or the Windows settings.
    Blocked,
}

pub fn state() -> Result<State, String> {
    KEYS.state(&current_exe()?)
}

pub fn set(enabled: bool) -> Result<State, String> {
    let exe = current_exe()?;
    if enabled {
        KEYS.enable(&exe)?;
    } else {
        KEYS.disable()?;
    }
    KEYS.state(&exe)
}

fn current_exe() -> Result<std::path::PathBuf, String> {
    std::env::current_exe().map_err(|error| format!("無法取得程式位置：{error}"))
}

fn command(exe: &Path) -> String {
    format!("\"{}\" {TRAY_ARGUMENT}", exe.display())
}

struct Keys {
    run: &'static str,
    /// Where Windows records which entries the user has switched off.
    approved: &'static str,
}

impl Keys {
    fn state(&self, exe: &Path) -> Result<State, String> {
        let Some(bytes) = read(self.run, RRF_RT_REG_SZ)? else {
            return Ok(State::Off);
        };
        let units = bytes
            .as_chunks()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .take_while(|unit| *unit != 0)
            .collect::<Vec<_>>();
        let registered = String::from_utf16_lossy(&units);
        if !registered.eq_ignore_ascii_case(&command(exe)) {
            return Ok(State::OtherCopy(registered));
        }
        // The first byte is odd while the entry is switched off.
        let approval = read(self.approved, RRF_RT_REG_BINARY)?;
        let blocked = approval.is_some_and(|bytes| bytes.first().is_some_and(|flag| flag & 1 == 1));
        Ok(if blocked { State::Blocked } else { State::On })
    }

    fn enable(&self, exe: &Path) -> Result<(), String> {
        let data = wide(&command(exe));
        // SAFETY: all strings are NUL-terminated and outlive the call; the size covers the
        // terminator, as REG_SZ requires.
        let error = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                wide(self.run).as_ptr(),
                wide(VALUE).as_ptr(),
                REG_SZ,
                data.as_ptr().cast(),
                size_of_val(data.as_slice()) as u32,
            )
        };
        check(error, "設定開機自動啟動")
    }

    fn disable(&self) -> Result<(), String> {
        // SAFETY: both strings are NUL-terminated and outlive the call.
        let error = unsafe {
            RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                wide(self.run).as_ptr(),
                wide(VALUE).as_ptr(),
            )
        };
        if error == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        check(error, "取消開機自動啟動")
    }
}

fn check(error: u32, action: &str) -> Result<(), String> {
    if error == ERROR_SUCCESS {
        return Ok(());
    }
    let reason = std::io::Error::from_raw_os_error(error as i32);
    Err(format!("無法{action}：{reason}"))
}

/// Our value under `key`, or `None` when the key or the value does not exist.
fn read(key: &str, kind: u32) -> Result<Option<Vec<u8>>, String> {
    let (key, value) = (wide(key), wide(VALUE));
    let get = |data: *mut c_void, size: &mut u32| {
        // SAFETY: the strings are NUL-terminated; data is null or `size` bytes long.
        unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                kind,
                null_mut(),
                data,
                size,
            )
        }
    };
    let mut size = 0;
    let error = get(null_mut(), &mut size);
    if error == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    check(error, "讀取開機自動啟動設定")?;
    let mut bytes = vec![0u8; size as usize];
    check(
        get(bytes.as_mut_ptr().cast(), &mut size),
        "讀取開機自動啟動設定",
    )?;
    bytes.truncate(size as usize);
    Ok(Some(bytes))
}

/// Keeps a window hidden while `hidden` is true. eframe always shows the main window
/// after its first frame, which would flash on screen and take the focus. The first
/// request to show it after `hidden` becomes false goes through and ends this.
/// Must be called on the thread that owns the window.
pub fn keep_hidden(window: usize, hidden: Arc<AtomicBool>) {
    let hidden = Arc::into_raw(hidden) as usize;
    // SAFETY: the procedure runs on the calling thread and releases the reference when it
    // removes itself, at the latest when the window is destroyed.
    unsafe {
        if SetWindowSubclass(window as HWND, Some(hidden_procedure), 1, hidden) == 0 {
            drop(Arc::from_raw(hidden as *const AtomicBool));
        }
    }
}

unsafe extern "system" fn hidden_procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    hidden: usize,
) -> LRESULT {
    // SAFETY: Windows passes valid, writable structures with both messages, which exist to
    // let a window change them. `hidden` stays valid until this procedure is removed.
    unsafe {
        let hidden = hidden as *const AtomicBool;
        let keep = (*hidden).load(Ordering::Acquire);
        let mut remove = message == WM_NCDESTROY;
        match message {
            // ShowWindow and SetWindowPos.
            WM_WINDOWPOSCHANGING => {
                let position = &mut *(lparam as *mut WINDOWPOS);
                if position.flags & SWP_SHOWWINDOW != 0 {
                    remove = !keep;
                    if keep {
                        position.flags &= !SWP_SHOWWINDOW;
                        position.flags |= SWP_NOACTIVATE | SWP_NOZORDER;
                    }
                }
            }
            // winit also writes the visible bit into the window style.
            WM_STYLECHANGING if wparam as i32 == GWL_STYLE => {
                let style = &mut *(lparam as *mut STYLESTRUCT);
                if keep {
                    style.styleNew &= !WS_VISIBLE;
                }
            }
            _ => {}
        }
        if remove {
            RemoveWindowSubclass(hwnd, Some(hidden_procedure), id);
            drop(Arc::from_raw(hidden));
        }
        DefSubclassProc(hwnd, message, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::null;
    use windows_sys::Win32::System::Registry::{REG_BINARY, RegDeleteTreeW};

    /// Never the real Run key: a failed test must not change what starts with Windows.
    const TEST: Keys = Keys {
        run: r"Software\RustScreenAutostartTest\Run",
        approved: r"Software\RustScreenAutostartTest\Approved",
    };

    struct Cleanup;
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let key = wide(r"Software\RustScreenAutostartTest");
            // SAFETY: the string is NUL-terminated; only this test's own key is deleted.
            unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key.as_ptr()) };
        }
    }

    #[test]
    fn registry_value_follows_the_switch_and_reports_other_copies() {
        let _cleanup = Cleanup;
        let exe = Path::new(r"D:\常用 工具\Rust Screen\rust-screen.exe");
        assert_eq!(TEST.state(exe), Ok(State::Off));
        assert_eq!(TEST.disable(), Ok(()));
        TEST.enable(exe).unwrap();
        assert_eq!(TEST.state(exe), Ok(State::On));
        // Windows paths ignore case.
        let same = Path::new(r"d:\常用 工具\rust screen\RUST-SCREEN.EXE");
        assert_eq!(TEST.state(same), Ok(State::On));
        assert_eq!(
            TEST.state(Path::new(r"C:\other\rust-screen.exe")),
            Ok(State::OtherCopy(
                r#""D:\常用 工具\Rust Screen\rust-screen.exe" --tray"#.into()
            ))
        );
        for (flag, expected) in [(3u8, State::Blocked), (2, State::On)] {
            let data = [flag, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];
            // SAFETY: strings are NUL-terminated and the size matches the array.
            let error = unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    wide(TEST.approved).as_ptr(),
                    wide(VALUE).as_ptr(),
                    REG_BINARY,
                    data.as_ptr().cast(),
                    data.len() as u32,
                )
            };
            assert_eq!(error, ERROR_SUCCESS);
            assert_eq!(TEST.state(exe), Ok(expected));
        }
        TEST.disable().unwrap();
        assert_eq!(TEST.state(exe), Ok(State::Off));
    }

    #[test]
    fn window_stays_hidden_until_it_is_opened() {
        use windows_sys::Win32::UI::WindowsAndMessaging::*;
        // SAFETY: STATIC is a system class; the window is used and destroyed on this thread.
        unsafe {
            let window = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                wide("STATIC").as_ptr(),
                null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            assert!(!window.is_null());
            let hidden = Arc::new(AtomicBool::new(true));
            keep_hidden(window as usize, hidden.clone());
            for _ in 0..2 {
                ShowWindow(window, SW_SHOW);
                let style = GetWindowLongW(window, GWL_STYLE) | WS_VISIBLE as i32;
                SetWindowLongW(window, GWL_STYLE, style);
                assert_eq!(IsWindowVisible(window), 0);
            }
            hidden.store(false, Ordering::Release);
            ShowWindow(window, SW_SHOWNA);
            assert_ne!(IsWindowVisible(window), 0);
            // Finished: hiding to the tray later is left to the application.
            assert_eq!(Arc::strong_count(&hidden), 1);
            DestroyWindow(window);

            let window = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                wide("STATIC").as_ptr(),
                null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            keep_hidden(window as usize, hidden.clone());
            DestroyWindow(window);
            assert_eq!(Arc::strong_count(&hidden), 1);
        }
    }
}
