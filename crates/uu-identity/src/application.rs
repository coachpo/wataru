// SPDX-License-Identifier: GPL-3.0-or-later
//! The issuer, registration parameters and shared key form one application.
//! A login session is separate and never stores the application signing key.

use crate::Error;
use reqwest::Url;
use serde::Deserialize;
use std::{
    net::IpAddr,
    path::{Path, PathBuf},
};

const DEFAULT_APPLICATION: &str = include_str!(env!("UU_BUNDLED_APPLICATION"));

/// Whether this build signs in to an account service, rather than only to an
/// isolated issuer on this machine.
pub fn serves_accounts() -> bool {
    serde_json::from_str::<Application>(DEFAULT_APPLICATION).is_ok_and(|app| match app.issuer {
        Issuer::Https(url) => https_url(&url, true).is_none(),
        Issuer::Loopback => false,
    })
}

/// Per-installation settings. The default uses the packaged application and
/// private, per-user state for the host or client profile.
/// No Debug or Serialize: an explicit override may contain signing material.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectConfig {
    api_base: Option<String>,
    pub(crate) api_ca: Option<PathBuf>,
    pub(crate) state_file: Option<PathBuf>,
    #[serde(skip)]
    pub(crate) state_dir: Option<PathBuf>,
    pub(crate) device_name: Option<String>,
    sign_key: Option<String>,
}

impl DirectConfig {
    /// Keep the profile's default files in this private directory instead of
    /// the per-user state directory. An explicit `state_file` still wins.
    pub fn in_directory(&mut self, dir: PathBuf) {
        self.state_dir = Some(dir);
    }

    /// Whether the account record has a place of its own.
    pub fn has_state_file(&self) -> bool {
        self.state_file.is_some()
    }

    /// Resolve file paths relative to the containing configuration file.
    pub fn resolve(&mut self, base: &Path) -> Result<(), Error> {
        for path in self.state_file.iter_mut().chain(self.api_ca.iter_mut()) {
            if path.as_os_str().is_empty() {
                return Err(Error::InvalidConfig);
            }
            *path = base.join(&*path);
        }
        Ok(())
    }

    pub(crate) fn application(&self, local: bool) -> Result<(Application, Url), Error> {
        let env = std::env::var("UU_SIGN_KEY").ok();
        self.prepare(DEFAULT_APPLICATION, env, local)
    }

    fn prepare(
        &self,
        bundled: &str,
        env: Option<String>,
        local: bool,
    ) -> Result<(Application, Url), Error> {
        if self
            .device_name
            .as_ref()
            .is_some_and(|s| s.trim().is_empty())
            || self
                .state_file
                .as_ref()
                .is_some_and(|p| p.as_os_str().is_empty())
        {
            return Err(Error::InvalidConfig);
        }
        let mut app: Application =
            serde_json::from_str(bundled).map_err(|_| Error::InvalidConfig)?;
        let origin = app.origin(self.api_base.as_deref(), local)?;
        if app.api_ca_pem.is_some() && self.api_ca.is_some() {
            return Err(Error::InvalidConfig);
        }
        // Choose once for the entire account flow. Rejection never triggers
        // another request with a different key.
        if let Some(key) = env
            .filter(|s| !s.is_empty())
            .or_else(|| self.sign_key.clone().filter(|s| !s.is_empty()))
        {
            app.sign_key = key;
        }
        if app.sign_key.is_empty() {
            return Err(Error::MissingKey);
        }
        Ok((app, origin))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Issuer {
    Loopback,
    Https(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Application {
    issuer: Issuer,
    pub api_ca_pem: Option<String>,
    pub sign_key: String,
    pub registration_path: String,
    pub app_id: String,
    pub platform: u32,
    pub version: String,
    pub version_code: String,
    pub channel: String,
    pub language: String,
    pub country: String,
    pub user_agent: Option<String>,
}

/// The account origin and the file service it selects share the same
/// transport and network restrictions, but never the same credentials.
pub(crate) fn https_url(value: &str, local: bool) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    if url.scheme() != "https"
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    if local
        && !url
            .host_str()
            .and_then(|h| h.trim_matches(['[', ']']).parse::<IpAddr>().ok())
            .is_some_and(|ip| ip.is_loopback())
    {
        return None;
    }
    Some(url)
}

impl Application {
    fn origin(&self, base: Option<&str>, local: bool) -> Result<Url, Error> {
        // A loopback-only package cannot be repointed to an external issuer,
        // even with a runtime key override. A packaged HTTPS origin is fixed.
        let endpoint = match (&self.issuer, base) {
            (Issuer::Loopback, Some(base)) if local => base,
            (Issuer::Loopback, None) => return Err(Error::TestApplication),
            (Issuer::Https(url), None) => url.as_str(),
            _ => return Err(Error::InvalidConfig),
        };
        let url = https_url(endpoint, local).ok_or(Error::InvalidConfig)?;
        if url.query().is_some() || url.path() != "/" {
            return Err(Error::InvalidConfig);
        }
        if self.platform == 0
            || !self.registration_path.starts_with("/api/v1/device/")
            || self.registration_path.split('/').skip(1).any(|s| {
                s.is_empty()
                    || !s
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            })
        {
            return Err(Error::InvalidConfig);
        }
        for field in [
            &self.app_id,
            &self.version,
            &self.version_code,
            &self.channel,
            &self.language,
            &self.country,
        ] {
            if field.is_empty()
                || !field
                    .bytes()
                    .all(|b| b.is_ascii_graphic() && b"&=".iter().all(|v| b != *v))
            {
                return Err(Error::InvalidConfig);
            }
        }
        if let Some(agent) = &self.user_agent
            && (agent.is_empty()
                || agent.len() > 256
                || !agent.bytes().all(|b| (0x20..=0x7e).contains(&b)))
        {
            return Err(Error::InvalidConfig);
        }
        Ok(url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    const TEST: &str = include_str!("loopback.json");
    const NETEASE: &str = include_str!("netease.json");

    fn install() -> DirectConfig {
        serde_json::from_value(json!({"device_name":"host","state_file":"account.json",
            "api_base":"https://127.0.0.1:51833"}))
        .unwrap()
    }

    #[test]
    fn one_bundled_key_for_first_login_and_later_requests() {
        let mut config = install();
        let select = |c: &DirectConfig, e: Option<&str>| {
            c.prepare(TEST, e.map(String::from), true)
                .unwrap()
                .0
                .sign_key
        };
        assert_eq!(select(&config, None), "uu-transport-loopback-fixture-v1");
        config.sign_key = Some(String::new());
        assert_eq!(
            select(&config, Some("")),
            "uu-transport-loopback-fixture-v1"
        );
        config.sign_key = Some("config".into());
        assert_eq!(select(&config, Some("")), "config");
        assert_eq!(select(&config, Some("env")), "env");
    }

    #[test]
    fn local_package_never_signs_for_external_endpoints() {
        assert!(matches!(
            DirectConfig::default().prepare(TEST, Some("override".into()), false),
            Err(Error::TestApplication)
        ));
        let mut config = install();
        assert!(config.prepare(TEST, None, false).is_err());
        for url in [
            "http://127.0.0.1",
            "https://127.0.0.1@issuer.invalid",
            "https://localhost",
            "https://[::1]:8000/#x",
            "https://127.0.0.1:8080/a",
            "https://127.0.0.1/?b=1",
            "https://192.0.2.1",
        ] {
            config.api_base = Some(url.into());
            assert!(config.prepare(TEST, Some("override".into()), true).is_err());
        }
        config.api_base = Some("https://[::1]:8080".into());
        assert!(config.prepare(TEST, None, true).is_ok());
    }

    #[test]
    fn packaged_issuer_is_implicit_and_cannot_be_substituted() {
        let mut config = install();
        let mut profile: Value = serde_json::from_str(TEST).unwrap();
        profile["issuer"] = json!({"https":"https://issuer.invalid"});
        profile["sign_key"] = json!("package-default");
        assert!(config.prepare(&profile.to_string(), None, false).is_err());
        config.api_base = None;
        assert!(config.prepare(&profile.to_string(), None, true).is_err());
        let (app, url) = config.prepare(&profile.to_string(), None, false).unwrap();
        assert_eq!(url.as_str(), "https://issuer.invalid/");
        assert_eq!(app.sign_key, "package-default");
        profile["api_ca_pem"] = json!("package-trust-root");
        config.api_ca = Some("override.pem".into());
        assert!(matches!(
            config.prepare(&profile.to_string(), None, false),
            Err(Error::InvalidConfig)
        ));
        config.api_ca = None;
        profile["sign_key"] = json!("");
        assert!(matches!(
            config.prepare(&profile.to_string(), None, false),
            Err(Error::MissingKey)
        ));
        profile["registration_path"] = json!("/api/v1/device/../login");
        assert!(matches!(
            config.prepare(&profile.to_string(), None, false),
            Err(Error::InvalidConfig)
        ));
    }

    #[test]
    fn official_application_matches_netease_service_contract() {
        let mut config = DirectConfig {
            api_base: Some("https://127.0.0.1:18443".into()),
            ..Default::default()
        };
        assert!(matches!(
            config.prepare(NETEASE, None, true),
            Err(Error::InvalidConfig)
        ));
        assert!(matches!(
            config.prepare(NETEASE, None, false),
            Err(Error::InvalidConfig)
        ));
        config.api_base = None;
        let (app, origin) = config.prepare(NETEASE, None, false).unwrap();
        assert_eq!(origin.as_str(), "https://api.nrd.nie.163.com/");
        assert_eq!(app.sign_key, "alWiSzXZTLu3WfFnw13uBru3");
        assert_eq!(app.registration_path, "/api/v1/device/windows/init");
        assert_eq!(app.app_id, "com.netease.gameviewer");
        assert_eq!(app.platform, 1);
        assert_eq!(
            (app.version.as_str(), app.version_code.as_str()),
            ("4.50.0.6652", "6652")
        );
        assert_eq!(
            (
                app.channel.as_str(),
                app.language.as_str(),
                app.country.as_str()
            ),
            ("gwqd", "zh-CN", "CN")
        );
        assert_eq!(
            app.user_agent.as_deref(),
            Some("UURemote/4.50.0 (Windows NT 10.0; Win64; x64)")
        );
        assert!(app.api_ca_pem.is_none());
    }

    #[test]
    fn explicitly_empty_settings_cannot_silently_select_a_different_device() {
        for field in ["device_name", "state_file", "api_ca"] {
            let mut cfg: DirectConfig = serde_json::from_value(json!({
                "api_base":"https://127.0.0.1:18443", (field):""
            }))
            .unwrap();
            let result = cfg
                .resolve(Path::new("/test"))
                .and_then(|_| cfg.prepare(TEST, None, true));
            assert!(matches!(result, Err(Error::InvalidConfig)));
        }
    }
}
