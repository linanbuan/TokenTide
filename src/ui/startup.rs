//! Explicit, per-user login setting. Never change another application’s entry.
use super::wide;
use std::{io, os::windows::ffi::OsStrExt, ptr::null_mut};
use windows_sys::Win32::{Foundation::*, System::Registry::*};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE: &str = "TokenTide";

fn command() -> io::Result<Vec<u16>> {
    let path = std::env::current_exe()?;
    let quote = 34u16;
    let cmd: Vec<_> = std::iter::once(quote)
        .chain(path.as_os_str().encode_wide())
        .chain([quote, 0])
        .collect();
    if cmd.len() > 260 {
        return Err(io::Error::other("程序路径太长，请将其移到较短的路径。"));
    }
    Ok(cmd)
}

fn check(code: u32) -> io::Result<()> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

fn active(subkey: &str, expected: &[u16]) -> io::Result<bool> {
    let mut buf = [0u16; 512];
    let mut bytes = std::mem::size_of_val(&buf) as u32;
    let code = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(subkey).as_ptr(),
            wide(VALUE).as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if code == ERROR_FILE_NOT_FOUND || code == ERROR_PATH_NOT_FOUND {
        return Ok(false);
    }
    check(code)?;
    if &buf[..bytes as usize / 2] != expected {
        return Err(io::Error::other(
            "发现指向其他路径的同名启动项，未覆盖。请先在原位置关闭自启。",
        ));
    }
    Ok(true)
}

fn toggle_at(subkey: &str, expected: &[u16]) -> io::Result<()> {
    let on = active(subkey, expected)?;
    let path = wide(subkey);
    let name = wide(VALUE);
    let code = unsafe {
        if on {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, path.as_ptr(), name.as_ptr())
        } else {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                path.as_ptr(),
                name.as_ptr(),
                REG_SZ,
                expected.as_ptr().cast(),
                std::mem::size_of_val(expected) as u32,
            )
        }
    };
    check(code)?;
    if active(subkey, expected)? == on {
        return Err(io::Error::other("自启设置未生效。"));
    }
    Ok(())
}

pub(super) fn enabled() -> io::Result<bool> {
    active(RUN, &command()?)
}
pub(super) fn toggle() -> io::Result<()> {
    toggle_at(RUN, &command()?)
}

#[test]
fn login_toggle_isolated() -> io::Result<()> {
    // Exercise a fresh volatile test key, never the real login settings.
    let subkey = format!(
        r"Software\TokenTideTest-{}-{}",
        std::process::id(),
        chrono::Local::now().timestamp_micros()
    );
    let path = wide(&subkey);
    let mut h = null_mut();
    let mut disp = 0;
    check(unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            0,
            null_mut(),
            REG_OPTION_VOLATILE,
            KEY_READ | KEY_WRITE,
            std::ptr::null(),
            &mut h,
            &mut disp,
        )
    })?;
    unsafe {
        RegCloseKey(h);
    }
    assert_eq!(disp, REG_CREATED_NEW_KEY);
    struct Cleanup(Vec<u16>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            unsafe {
                RegDeleteKeyW(HKEY_CURRENT_USER, self.0.as_ptr());
            }
        }
    }
    let _cleanup = Cleanup(path);
    let cmd = command()?;
    assert_eq!(cmd[0], 34);
    assert!(cmd.ends_with(&[34, 0]));
    assert!(!active(&subkey, &cmd)?);
    toggle_at(&subkey, &cmd)?;
    assert!(active(&subkey, &cmd)?);
    assert!(toggle_at(&subkey, &wide("other")).is_err());
    assert!(active(&subkey, &cmd)?);
    toggle_at(&subkey, &cmd)?;
    assert!(!active(&subkey, &cmd)?);
    Ok(())
}
