// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware details are read only for registration and are not logged or
//! stored with the persistent installation identifiers. No display server
//! or graphics library is initialized.

use crate::store::Session;
use serde_json::{Value, json};
#[cfg(target_os = "linux")]
use std::fs;

const MAX_FIELD: usize = 256;
const NOMINAL_SCREEN: &str = "1920x1080";

fn limit(value: &str, fallback: &str) -> String {
    let line = value.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        fallback.to_owned()
    } else {
        line.chars().take(MAX_FIELD).collect()
    }
}

#[cfg(target_os = "linux")]
fn read_text(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

#[cfg(any(target_os = "linux", test))]
fn release_name(contents: &str) -> Option<String> {
    contents.lines().find_map(|line| {
        let value = line.strip_prefix("PRETTY_NAME=")?.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value)
            .trim();
        (!value.is_empty()).then(|| limit(value, "Linux"))
    })
}

#[cfg(any(target_os = "linux", test))]
fn cpu_name_from(contents: &str) -> Option<String> {
    contents.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if matches!(key.trim(), "model name" | "Hardware" | "Processor") {
            let value = limit(value, "");
            (!value.is_empty()).then_some(value)
        } else {
            None
        }
    })
}

#[cfg(any(target_os = "linux", test))]
fn memory_from(contents: &str) -> u64 {
    contents
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|value| value.split_whitespace().next())
        .and_then(|kb| kb.parse::<u64>().ok())
        .map_or(0, |kb| kb / 1024)
}

#[cfg(any(target_os = "linux", test))]
fn mac_from(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && value != "00:00:00:00:00:00")
        .then(|| value.to_uppercase().replace(':', "-"))
}

#[cfg(target_os = "linux")]
fn os_name() -> String {
    let contents = read_text("/etc/os-release");
    release_name(&contents).unwrap_or_else(|| "Linux".into())
}

#[cfg(target_os = "macos")]
fn sysctl_bytes(name: &'static [u8], limit_len: usize) -> Option<Vec<u8>> {
    let mut len = 0usize;
    // SAFETY: querying the size first passes a null output pointer; the second
    // call writes at most `len` bytes into an owned buffer of that size.
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr().cast(),
            std::ptr::null_mut(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || len == 0 || len > limit_len {
        return None;
    }
    let mut buffer = vec![0u8; len];
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr().cast(),
            buffer.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0).then(|| {
        buffer.truncate(len);
        buffer
    })
}

#[cfg(target_os = "macos")]
fn sysctl_string(name: &'static [u8]) -> Option<String> {
    let bytes = sysctl_bytes(name, 512)?;
    let value = String::from_utf8_lossy(&bytes);
    let value = limit(value.trim_end_matches('\0'), "");
    (!value.is_empty()).then_some(value)
}

#[cfg(target_os = "macos")]
fn os_name() -> String {
    sysctl_string(b"kern.osproductversion\0")
        .map(|version| format!("macOS {version}"))
        .unwrap_or_else(|| "macOS".into())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn os_name() -> String {
    limit(std::env::consts::OS, "Unknown")
}

#[cfg(target_os = "linux")]
fn cpu_name() -> String {
    let contents = read_text("/proc/cpuinfo");
    cpu_name_from(&contents).unwrap_or_else(|| limit(std::env::consts::ARCH, "Unknown"))
}

#[cfg(target_os = "macos")]
fn cpu_name() -> String {
    sysctl_string(b"machdep.cpu.brand_string\0")
        .unwrap_or_else(|| limit(std::env::consts::ARCH, "Unknown"))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn cpu_name() -> String {
    limit(std::env::consts::ARCH, "Unknown")
}

#[cfg(target_os = "linux")]
fn base_board() -> String {
    let vendor = limit(&read_text("/sys/class/dmi/id/board_vendor"), "");
    let name = limit(&read_text("/sys/class/dmi/id/board_name"), "");
    let combined = [vendor, name]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    limit(&combined, "Unknown")
}

#[cfg(target_os = "macos")]
fn base_board() -> String {
    sysctl_string(b"hw.model\0").unwrap_or_else(|| "Apple".into())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn base_board() -> String {
    "Unknown".into()
}

#[cfg(target_os = "linux")]
fn video() -> Vec<String> {
    let mut entries = fs::read_dir("/sys/class/drm")
        .map(|dir| {
            dir.flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    (name.starts_with("card") && !name.contains('-')).then_some(name)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    entries.sort();
    let mut out = Vec::new();
    for name in entries {
        let device = format!("/sys/class/drm/{name}/device");
        let vendor = limit(&read_text(&format!("{device}/vendor")), "")
            .trim_start_matches("0x")
            .to_owned();
        let product = limit(&read_text(&format!("{device}/device")), "")
            .trim_start_matches("0x")
            .to_owned();
        if !vendor.is_empty() && !product.is_empty() {
            out.push(format!("PCI {vendor}:{product}"));
        }
    }
    if out.is_empty() {
        out.push("Unknown".into());
    }
    out
}

#[cfg(target_os = "macos")]
fn video() -> Vec<String> {
    vec!["Apple".into()]
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn video() -> Vec<String> {
    vec!["Unknown".into()]
}

#[cfg(target_os = "linux")]
fn mac_address() -> String {
    let mut names = fs::read_dir("/sys/class/net")
        .map(|dir| {
            dir.flatten()
                .filter(|entry| entry.path().join("device").exists())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    names.sort();
    names
        .into_iter()
        .find_map(|name| mac_from(&read_text(&format!("/sys/class/net/{name}/address"))))
        .unwrap_or_default()
}

#[cfg(not(target_os = "linux"))]
fn mac_address() -> String {
    String::new()
}

#[cfg(target_os = "linux")]
fn memory_mb() -> u64 {
    memory_from(&read_text("/proc/meminfo"))
}

#[cfg(target_os = "macos")]
fn memory_mb() -> u64 {
    sysctl_bytes(b"hw.memsize\0", 8)
        .and_then(|bytes| bytes.try_into().ok())
        .map(|bytes| u64::from_ne_bytes(bytes) / (1024 * 1024))
        .unwrap_or(0)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn memory_mb() -> u64 {
    0
}

pub(crate) fn details(session: &Session, name: String) -> Value {
    json!({
        "name": limit(&name, "uu-transport"),
        "client_id": session.client_id,
        "system_id": session.system_id,
        "machine_guid": session.machine_guid,
        "os": os_name(),
        "base_board": base_board(),
        "cpu": cpu_name(),
        "video": video(),
        "mac": mac_address(),
        "memory": memory_mb(),
        "screen": NOMINAL_SCREEN,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    #[test]
    fn parses_service_registration_metadata_without_extra_copy() {
        assert_eq!(
            release_name("PRETTY_NAME=\"Debian GNU/Linux 12 (bookworm)\"\n"),
            Some("Debian GNU/Linux 12 (bookworm)".into())
        );
        assert_eq!(release_name("NAME=Linux\n"), None);
        assert_eq!(
            cpu_name_from("processor : 0\nmodel name : Example CPU\n"),
            Some("Example CPU".into())
        );
        assert_eq!(memory_from("MemTotal:       2048000 kB\n"), 2000);
        assert_eq!(
            mac_from("aa:bb:cc:dd:ee:ff"),
            Some("AA-BB-CC-DD-EE-FF".into())
        );
        assert_eq!(mac_from("00:00:00:00:00:00"), None);
        assert_eq!(limit("first\nsecond", "fallback"), "first");
        assert_eq!(limit("  ", "fallback"), "fallback");
    }

    #[test]
    fn registration_body_has_the_full_platform_neutral_schema() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("id"), "synthetic".into());
        let attempt = store.begin().unwrap();
        let body = details(&attempt.session, "uu-host-test".into());
        let object = body.as_object().unwrap();
        let expected = [
            "name",
            "client_id",
            "system_id",
            "machine_guid",
            "os",
            "base_board",
            "cpu",
            "video",
            "mac",
            "memory",
            "screen",
        ]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            object
                .keys()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>(),
            expected
        );
        assert_eq!(body["name"], "uu-host-test");
        assert_eq!(body["client_id"], attempt.session.client_id);
        assert_eq!(body["system_id"], attempt.session.system_id);
        assert_eq!(body["machine_guid"], attempt.session.machine_guid);
        assert!(!body["os"].as_str().unwrap().is_empty());
        assert!(!body["base_board"].as_str().unwrap().is_empty());
        assert!(!body["cpu"].as_str().unwrap().is_empty());
        assert!(body["video"].as_array().is_some_and(
            |v| !v.is_empty() && v.iter().all(|x| x.as_str().is_some_and(|s| !s.is_empty()))
        ));
        assert!(body["mac"].is_string());
        assert!(body["memory"].is_u64());
        assert_eq!(body["screen"], "1920x1080");
    }
}
