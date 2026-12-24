// SPDX-License-Identifier: GPL-3.0-or-later
//! Read from sysctl only. No display, IORegistry or network interface query.

use super::limit;
use std::{ffi::CStr, ptr::null_mut};

fn sysctl(name: &CStr) -> Option<Vec<u8>> {
    let mut len = 0usize;
    // SAFETY: a null output pointer only asks for the size.
    let sized =
        unsafe { libc::sysctlbyname(name.as_ptr(), null_mut(), &raw mut len, null_mut(), 0) };
    if sized != 0 || len == 0 || len > 512 {
        return None;
    }
    let mut value = vec![0u8; len];
    // SAFETY: at most `len` bytes are written into the buffer of that size.
    let read = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            &raw mut len,
            null_mut(),
            0,
        )
    };
    value.truncate(len);
    (read == 0).then_some(value)
}

fn text(name: &CStr) -> Option<String> {
    let value = sysctl(name)?;
    let value = limit(String::from_utf8_lossy(&value).trim_end_matches('\0'), "");
    (!value.is_empty()).then_some(value)
}

pub fn os_name() -> String {
    text(c"kern.osproductversion").map_or_else(|| "macOS".into(), |v| format!("macOS {v}"))
}

pub fn cpu_name() -> String {
    text(c"machdep.cpu.brand_string").unwrap_or_else(|| std::env::consts::ARCH.into())
}

pub fn base_board() -> String {
    text(c"hw.model").unwrap_or_else(|| "Apple".into())
}

pub fn video() -> Vec<String> {
    vec!["Apple".into()]
}

pub fn mac_address() -> String {
    String::new()
}

pub fn memory_mb() -> u64 {
    sysctl(c"hw.memsize")
        .and_then(|bytes| bytes.try_into().ok())
        .map_or(0, |bytes| u64::from_ne_bytes(bytes) / (1024 * 1024))
}
