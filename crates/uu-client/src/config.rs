// SPDX-License-Identifier: GPL-3.0-or-later

use crate::error::Error;
use serde::Deserialize;
use std::path::Path;
use uu_identity::{Direct, DirectConfig, serves_accounts};
use uu_runtime::Session;

/// Only trust, network scope and the account application. The device and
/// target belong to one invocation and are not read from a file.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct File {
    identity: Identity,
    session: Session,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Identity {
    direct: DirectConfig,
}

pub fn load(path: Option<&Path>, state_dir: Option<&Path>) -> Result<(Session, Direct), Error> {
    if state_dir.is_some_and(|dir| !dir.is_absolute()) {
        return Err(Error::Config("the state directory must be absolute"));
    }
    // A loopback build reaches nothing without the settings of its fixture, and
    // a supervising program passes only the state directory.
    let fixture = state_dir
        .filter(|_| !serves_accounts())
        .map(|dir| dir.join("client.toml"))
        .filter(|path| path.exists());
    let mut file = File::default();
    if let Some(path) = path.or(fixture.as_deref()) {
        // The process later moves into its state directory.
        let path = std::path::absolute(path)?;
        // Do not echo a line of the file with a parse error.
        file = toml::from_str(&std::fs::read_to_string(&path)?)
            .map_err(|_| Error::Config("invalid client TOML or unknown field"))?;
        let base = path.parent().unwrap_or(Path::new("."));
        file.identity.direct.resolve(base)?;
        file.session.resolve(base).map_err(Error::Config)?;
    }
    if let Some(dir) = state_dir {
        file.identity.direct.in_directory(dir.to_owned());
    }
    let account = Direct::new(file.identity.direct, "client", file.session.loopback_only)?;
    Ok((file.session, account))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_directory_holds_the_account_and_settings_are_strict() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            load(None, Some(Path::new("relative"))),
            Err(Error::Config(_))
        ));
        let path = dir.path().join("client.toml");
        let body = "[identity.direct]\napi_base='https://127.0.0.1:18443'\n[session]\nloopback_only=true\n";
        std::fs::write(&path, body).unwrap();
        let (session, account) = load(Some(&path), Some(dir.path())).unwrap();
        assert!(session.loopback_only);
        assert_eq!(account.state_file(), dir.path().join("client.account.json"));
        assert!(load(None, Some(dir.path())).unwrap().0.loopback_only);
        for bad in [
            format!("{body}device='private-marker'"),
            format!("{body}[mapping]\nservice='private-marker'"),
        ] {
            std::fs::write(&path, bad).unwrap();
            let error = load(Some(&path), Some(dir.path())).err().unwrap();
            assert!(!error.to_string().contains("private-marker"));
        }
    }
}
