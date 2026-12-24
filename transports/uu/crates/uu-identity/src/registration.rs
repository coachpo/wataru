// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware details are read only for registration and are not logged or
//! stored with the persistent installation identifiers. No display server
//! or graphics library is initialized.

#[cfg(target_os = "linux")]
#[path = "registration/linux.rs"]
mod system;
#[cfg(target_os = "macos")]
#[path = "registration/macos.rs"]
mod system;

use crate::store::Session;
use serde_json::{Value, json};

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

pub(crate) fn details(session: &Session, name: String) -> Value {
    json!({
        "name": limit(&name, "uu-transport"),
        "client_id": session.client_id,
        "system_id": session.system_id,
        "machine_guid": session.machine_guid,
        "os": system::os_name(),
        "base_board": system::base_board(),
        "cpu": system::cpu_name(),
        "video": system::video(),
        "mac": system::mac_address(),
        "memory": system::memory_mb(),
        "screen": NOMINAL_SCREEN,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    #[test]
    fn a_field_is_one_bounded_line() {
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
