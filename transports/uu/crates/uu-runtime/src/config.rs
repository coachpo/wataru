use crate::Error;
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use uu_identity::{Direct, DirectConfig};
use uu_mapping::Limits;
use uu_rtc::Network;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    pub session: Session,
    limits: Options,
    identity: Identity,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Identity {
    profile: String,
    direct: DirectConfig,
}

impl Default for Identity {
    fn default() -> Self {
        Self {
            profile: "host".into(),
            direct: DirectConfig::default(),
        }
    }
}

/// Trust and network scope of a session, the same for both roles.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Session {
    pub signaling_ca: Option<PathBuf>,
    pub turn_ca: Option<PathBuf>,
    pub loopback_only: bool,
}

impl Session {
    /// Make the CA paths relative to `base` and check that they exist.
    pub fn resolve(&mut self, base: &Path) -> Result<(), &'static str> {
        for file in [&mut self.signaling_ca, &mut self.turn_ca]
            .into_iter()
            .flatten()
        {
            *file = base.join(&*file);
            if !file.is_file() {
                return Err("missing CA file");
            }
        }
        Ok(())
    }

    pub fn network(&self) -> Network {
        if self.loopback_only {
            Network::Loopback
        } else {
            Network::System
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Options {
    max_streams: Option<usize>,
    buffer_bytes: Option<usize>,
    connect_timeout_ms: Option<u32>,
    stall_timeout_ms: Option<u32>,
}

impl Config {
    pub fn load(path: Option<&Path>, run: bool) -> Result<(Self, Direct), Error> {
        let mut cfg = Self::default();
        if let Some(path) = path {
            let contents = std::fs::read_to_string(path)?;
            // Reject old allowlists instead of silently turning a restricted
            // configuration into viewer-selected access.
            cfg = toml::from_str(&contents).map_err(|_| {
                Error::Config(
                    "invalid host TOML; services, mapping and provider settings are not supported",
                )
            })?;
            let base = path.parent().unwrap_or(Path::new("."));
            cfg.identity.direct.resolve(base)?;
            if run {
                cfg.session.resolve(base).map_err(Error::Config)?;
            }
        }
        let limits = cfg.limits();
        if limits.max_streams == 0
            || limits.buffer_bytes == 0
            || limits.connect_timeout.is_zero()
            || limits.stall_timeout.is_zero()
        {
            return Err(Error::Config("invalid stream limits"));
        }
        let identity = std::mem::take(&mut cfg.identity);
        // Only this name owns the host's record in the default directory.
        if identity.profile != "host" && !identity.direct.has_state_file() {
            return Err(uu_identity::Error::InvalidConfig.into());
        }
        let account = Direct::new(
            identity.direct,
            &identity.profile,
            cfg.session.loopback_only,
        )?;
        Ok((cfg, account))
    }

    pub fn limits(&self) -> Limits {
        let defaults = Limits::default();
        Limits {
            buffer_bytes: self.limits.buffer_bytes.unwrap_or(defaults.buffer_bytes),
            max_streams: self.limits.max_streams.unwrap_or(defaults.max_streams),
            connect_timeout: self
                .limits
                .connect_timeout_ms
                .map(|n| Duration::from_millis(n.into()))
                .unwrap_or(defaults.connect_timeout),
            stall_timeout: self
                .limits
                .stall_timeout_ms
                .map(|n| Duration::from_millis(n.into()))
                .unwrap_or(defaults.stall_timeout),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_obsolete_destination_policies_without_disclosing_their_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.toml");
        for old in [
            "[services.http]\ntarget='127.0.0.1:8080'",
            "[[mapping]]\nservice='private-marker'",
            "[identity]\nprovider='id.sock'",
            "[session]\ndevice='private-marker'",
        ] {
            std::fs::write(&path, old).unwrap();
            let error = Config::load(Some(&path), true).err().unwrap();
            assert!(matches!(error, Error::Config(_)));
            assert!(!error.to_string().contains("private-marker"));
        }
    }

    #[test]
    fn no_rules_are_required_and_test_endpoints_stay_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.toml");
        let body = "[identity.direct]\napi_base='https://127.0.0.1:18443'\nstate_file='state/host.json'\n[session]\nloopback_only=true\n";
        std::fs::write(&path, body).unwrap();
        let (config, account) = Config::load(Some(&path), true).unwrap();
        assert_eq!(account.state_file(), dir.path().join("state/host.json"));
        assert!(config.session.network() == Network::Loopback);
        std::fs::write(&path, format!("{body}signaling_ca='missing.pem'")).unwrap();
        assert!(Config::load(Some(&path), false).is_ok());
        assert!(matches!(
            Config::load(Some(&path), true),
            Err(Error::Config("missing CA file"))
        ));
        std::fs::write(&path, format!("{body}[limits]\nmax_streams=0")).unwrap();
        assert!(matches!(
            Config::load(Some(&path), true),
            Err(Error::Config("invalid stream limits"))
        ));
    }
}
