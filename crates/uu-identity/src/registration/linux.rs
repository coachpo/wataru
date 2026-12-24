// SPDX-License-Identifier: GPL-3.0-or-later
//! Read from /proc, /sys and /etc only.

use super::limit;
use std::fs;

fn read_text(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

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

fn memory_from(contents: &str) -> u64 {
    contents
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|value| value.split_whitespace().next())
        .and_then(|kb| kb.parse::<u64>().ok())
        .map_or(0, |kb| kb / 1024)
}

fn mac_from(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && value != "00:00:00:00:00:00")
        .then(|| value.to_uppercase().replace(':', "-"))
}

pub fn os_name() -> String {
    let contents = read_text("/etc/os-release");
    release_name(&contents).unwrap_or_else(|| "Linux".into())
}

pub fn cpu_name() -> String {
    let contents = read_text("/proc/cpuinfo");
    cpu_name_from(&contents).unwrap_or_else(|| limit(std::env::consts::ARCH, "Unknown"))
}

pub fn base_board() -> String {
    let vendor = limit(&read_text("/sys/class/dmi/id/board_vendor"), "");
    let name = limit(&read_text("/sys/class/dmi/id/board_name"), "");
    let combined = [vendor, name]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    limit(&combined, "Unknown")
}

pub fn video() -> Vec<String> {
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

pub fn mac_address() -> String {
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

pub fn memory_mb() -> u64 {
    memory_from(&read_text("/proc/meminfo"))
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }
}
