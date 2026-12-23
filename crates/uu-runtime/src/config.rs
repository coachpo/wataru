use crate::{Error, Role, account::Account};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashSet},
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use uu_identity::{Direct, DirectConfig, Provider};
use uu_mapping::Limits;
use uu_rtc::Network;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub identity: Identity,
    #[serde(default)]
    pub session: Session,
    #[serde(default)]
    pub services: BTreeMap<String, Service>,
    #[serde(default)]
    pub mapping: Vec<Mapping>,
    #[serde(default)]
    limits: Options,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    profile: String,
    provider: Option<PathBuf>,
    direct: Option<DirectConfig>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Session {
    pub device: Option<String>,
    pub signaling_ca: Option<PathBuf>,
    pub turn_ca: Option<PathBuf>,
    pub loopback_only: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub target: SocketAddr,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mapping {
    pub listen: SocketAddr,
    pub service: String,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Options {
    max_streams: Option<usize>,
    window_bytes: Option<u32>,
    connect_timeout_ms: Option<u32>,
    stall_timeout_ms: Option<u32>,
}

impl Config {
    pub fn load(path: &Path, role: Option<Role>) -> Result<Self, Error> {
        let contents = std::fs::read_to_string(path)?;
        // Do not echo a line of user configuration with a TOML parse error.
        // Enrollment and device discovery precede choosing the target.
        let mut cfg = match role {
            Some(role) => Self::parse(&contents, role)?,
            None => Self::parse_identity(&contents)?,
        };
        let base = path.parent().unwrap_or(Path::new("."));
        if let Some(path) = &mut cfg.identity.provider {
            *path = base.join(&*path);
        }
        if let Some(direct) = &mut cfg.identity.direct {
            direct.resolve(base)?;
        }
        // Login and discovery precede WSS and TURN setup. Neither needs
        // those trust files or a complete routing table.
        if role.is_none() {
            return Ok(cfg);
        }
        for file in [&mut cfg.session.signaling_ca, &mut cfg.session.turn_ca]
            .into_iter()
            .flatten()
        {
            if file.as_os_str().is_empty() {
                return Err(Error::Config("missing CA path"));
            }
            *file = base.join(&*file);
            if !file.is_file() {
                return Err(Error::Config("missing CA file"));
            }
        }
        Ok(cfg)
    }

    fn parse_identity(contents: &str) -> Result<Self, Error> {
        let cfg: Self = toml::from_str(contents)
            .map_err(|_| Error::Config("invalid TOML, field or socket address"))?;
        if cfg.identity.profile.trim().is_empty()
            || cfg.identity.provider.is_some() == cfg.identity.direct.is_some()
            || cfg
                .identity
                .provider
                .as_ref()
                .is_some_and(|s| s.as_os_str().is_empty())
        {
            return Err(Error::Config(
                "set identity.profile and exactly one of identity.direct or identity.provider",
            ));
        }
        Ok(cfg)
    }

    fn parse(contents: &str, role: Role) -> Result<Self, Error> {
        let cfg = Self::parse_identity(contents)?;
        match role {
            Role::Client => {
                if cfg
                    .session
                    .device
                    .as_ref()
                    .is_none_or(|s| s.trim().is_empty())
                    || cfg.mapping.is_empty()
                    || !cfg.services.is_empty()
                {
                    return Err(Error::Config(
                        "client requires session.device and mapping, no services",
                    ));
                }
                let mut listeners = HashSet::new();
                for m in &cfg.mapping {
                    if !m.listen.ip().is_loopback()
                        || !uu_wire::valid_service(&m.service)
                        || (m.listen.port() != 0 && !listeners.insert(m.listen))
                    {
                        return Err(Error::Config(
                            "expected unique loopback listeners and named services",
                        ));
                    }
                }
            }
            Role::Host => {
                if cfg.session.device.is_some()
                    || !cfg.mapping.is_empty()
                    || cfg.services.is_empty()
                {
                    return Err(Error::Config(
                        "host requires services, no device or mapping",
                    ));
                }
                for (id, s) in &cfg.services {
                    if !uu_wire::valid_service(id)
                        || !s.target.ip().is_loopback()
                        || s.target.port() == 0
                    {
                        return Err(Error::Config(
                            "expected named services with fixed loopback targets",
                        ));
                    }
                }
            }
        }
        let limits = cfg.limits();
        if limits.max_streams == 0
            || limits.window == 0
            || limits.connect_timeout.is_zero()
            || limits.stall_timeout.is_zero()
            || limits
                .max_streams
                .checked_mul((limits.window as usize) + uu_wire::CHUNK)
                .is_none()
        {
            return Err(Error::Config("invalid stream limits"));
        }
        Ok(cfg)
    }

    pub fn packaged_account(role: Role) -> Result<Account, Error> {
        Ok(Account::Direct(Box::new(Direct::new(
            DirectConfig::default(),
            role.default_profile(),
            false,
        )?)))
    }

    pub fn take_account(&mut self, role: Role) -> Result<Account, Error> {
        if let Some(direct) = self.identity.direct.take() {
            if direct.uses_default_state() && self.identity.profile != role.default_profile() {
                return Err(Error::Config(
                    "set identity.direct.state_file for a non-default profile",
                ));
            }
            return Ok(Account::Direct(Box::new(Direct::new(
                direct,
                &self.identity.profile,
                self.session.loopback_only,
            )?)));
        }
        let socket = self
            .identity
            .provider
            .take()
            .ok_or(Error::Config("missing identity provider"))?;
        Ok(Account::Local(Provider::new(
            socket,
            self.identity.profile.clone(),
        )))
    }

    pub fn limits(&self) -> Limits {
        let defaults = Limits::default();
        Limits {
            window: self.limits.window_bytes.unwrap_or(defaults.window),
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

    pub fn network(&self) -> Network {
        if self.session.loopback_only {
            Network::Loopback
        } else {
            Network::System
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const ID: &str = "[identity]\nprovider='id.sock'\nprofile='test'\n";

    #[test]
    fn account_commands_ignore_unused_session_roots_but_run_validates_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.toml");
        std::fs::write(&path, "[identity]\nprofile='host'\n[identity.direct]\n[session]\nsignaling_ca='not-yet-provisioned.pem'\n[services.http]\ntarget='127.0.0.1:8080'").unwrap();
        let mut cfg = Config::load(&path, None).unwrap();
        assert!(matches!(
            cfg.take_account(Role::Client),
            Err(Error::Config(_))
        ));
        assert!(matches!(
            Config::load(&path, Some(Role::Host)),
            Err(Error::Config("missing CA file"))
        ));
    }

    #[test]
    fn a_direct_login_needs_neither_a_provider_nor_a_selected_peer() {
        let direct = "[identity]\nprofile='test'\n[identity.direct]\ndevice_name='host'\nstate_file='state/host.json'\n";
        assert!(Config::parse_identity(direct).is_ok());
        assert!(Config::parse(direct, Role::Client).is_err());
        assert!(Config::parse(direct, Role::Host).is_err());
        assert!(
            Config::parse_identity(
                &direct.replace("[identity.direct]", "provider='id.sock'\n[identity.direct]")
            )
            .is_err()
        );
        assert!(Config::parse_identity("[identity]\nprofile='test'").is_err());
        let invalid = format!("{direct}sign_keey='private-marker'\n");
        let error = Config::parse_identity(&invalid).err().unwrap().to_string();
        assert!(!error.contains("private-marker"));
    }

    #[test]
    fn only_a_named_local_service_can_be_a_destination() {
        for target in [
            "127.0.0.1:0",
            "0.0.0.0:80",
            "host.example:80",
            "10.0.0.1:8080",
        ] {
            assert!(
                Config::parse(
                    &format!("{ID}[services.web]\ntarget='{target}'"),
                    Role::Host
                )
                .is_err()
            );
        }
        let cfg = format!("{ID}[services.web]\ntarget='[::1]:8080'");
        assert!(Config::parse(&cfg, Role::Host).is_ok());
        assert!(Config::parse(&cfg, Role::Client).is_err());
    }

    #[test]
    fn rejects_wrong_role_duplicate_rules_and_empty_window() {
        let listen = "[[mapping]]\nlisten='127.0.0.1:40512'\nservice='tunnel'\n";
        let cfg = format!("{ID}[session]\ndevice='host'\n{listen}");
        assert!(Config::parse(&cfg, Role::Client).is_ok());
        assert!(Config::parse(&cfg, Role::Host).is_err());
        assert!(Config::parse(&format!("{cfg}{listen}"), Role::Client).is_err());
        assert!(Config::parse(&format!("{cfg}[limits]\nwindow_bytes=0"), Role::Client).is_err());
        assert!(Config::parse(&cfg.replace("127.0.0.1", "0.0.0.0"), Role::Client).is_err());
    }
}
