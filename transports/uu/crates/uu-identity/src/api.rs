// SPDX-License-Identifier: GPL-3.0-or-later

//! Account requests use the bundled application profile and this installation's own login.
mod card;

use crate::{
    Controller, Device, Error, LOGIN_EXPIRED, LOGIN_TIMEOUT, LoginEvent, MAX_REPLY, RPC_TIMEOUT,
    Room, Status,
    application::{Application, DirectConfig},
    enrollment,
    store::{Session, Store},
};
use hmac::{Hmac, Mac};
use reqwest::{
    Client, Method, RequestBuilder, StatusCode, Url,
    header::{AUTHORIZATION, COOKIE, HeaderMap, HeaderValue},
};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::timeout;

fn http(roots_file: Option<&Path>, bundled_ca: Option<&str>, idle: usize) -> Result<Client, Error> {
    let mut roots = rustls::RootCertStore::empty();
    let file = roots_file
        .map(fs::read)
        .transpose()
        .map_err(|_| Error::InvalidConfig)?;
    if let Some(mut pem) = bundled_ca.map(str::as_bytes).or(file.as_deref()) {
        for cert in rustls_pemfile::certs(&mut pem) {
            roots
                .add(cert.map_err(|_| Error::InvalidConfig)?)
                .map_err(|_| Error::InvalidConfig)?;
        }
        if roots.is_empty() {
            return Err(Error::InvalidConfig);
        }
    } else {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        // Also honor the platform CA bundle when present, matching the
        // official client's trust of the system roots without requiring one.
        for path in [
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/tls/certs/ca-bundle.crt",
            "/etc/ssl/cert.pem",
        ] {
            if let Ok(bytes) = fs::read(path) {
                for cert in rustls_pemfile::certs(&mut &bytes[..]).flatten() {
                    let _ = roots.add(cert);
                }
            }
        }
    }
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|_| Error::InvalidConfig)?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Client::builder()
        .no_proxy()
        .https_only(true)
        .use_preconfigured_tls(tls)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .pool_max_idle_per_host(idle)
        .timeout(RPC_TIMEOUT)
        .build()
        .map_err(|_| Error::InvalidConfig)
}

pub(crate) struct Api {
    app: Application,
    origin: Url,
    client: Client,
}

fn request_error(e: reqwest::Error) -> Error {
    if e.is_timeout() {
        Error::Timeout
    } else {
        Error::Unavailable
    }
}

fn sensitive(s: &str) -> Result<HeaderValue, Error> {
    let mut v = HeaderValue::from_str(s).map_err(|_| Error::InvalidResponse)?;
    v.set_sensitive(true);
    Ok(v)
}

pub(crate) fn field<'a>(data: &'a Value, key: &str) -> Result<&'a str, Error> {
    data.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or(Error::InvalidResponse)
}

async fn json_response(request: RequestBuilder) -> Result<(StatusCode, Value), Error> {
    let mut response = request.send().await.map_err(request_error)?;
    let status = response.status();
    if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
        return Err(Error::Unavailable);
    }
    if status.is_redirection() {
        return Err(Error::Denied);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(request_error)? {
        if bytes.len() + chunk.len() > MAX_REPLY as usize {
            return Err(Error::InvalidResponse);
        }
        bytes.extend_from_slice(&chunk);
    }
    let reply = serde_json::from_slice(&bytes).map_err(|_| Error::InvalidResponse)?;
    Ok((status, reply))
}

impl Api {
    fn headers(
        &self,
        method: &Method,
        path: &str,
        body: &[u8],
        session: &Session,
    ) -> Result<HeaderMap, Error> {
        let c = &self.app;
        let platform = c.platform.to_string();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::InvalidConfig)?
            .as_secs()
            .to_string();
        let mut fields = BTreeMap::from([
            ("x-param-plat", platform.as_str()),
            ("x-param-vn", &c.version),
            ("x-param-vc", &c.version_code),
            ("x-param-pkgn", &c.app_id),
            ("x-param-chn", &c.channel),
            ("x-param-lang", &c.language),
            ("x-param-cnt", &c.country),
            ("x-param-ts", &now),
        ]);
        for (k, v) in [
            ("x-param-client-id", &session.client_id),
            ("x-param-system-id", &session.system_id),
            ("x-param-device-id", &session.device_id),
            ("x-param-user-id", &session.user_id),
        ] {
            if !v.is_empty() {
                fields.insert(k, v);
            }
        }
        // Sign exactly the request target and bytes submitted below, including
        // the distinction between an empty POST and a JSON object.
        let mut signer = Hmac::<Sha256>::new_from_slice(c.sign_key.as_bytes())
            .map_err(|_| Error::InvalidConfig)?;
        signer.update(method.as_str().as_bytes());
        signer.update(path.as_bytes());
        let mut headers = HeaderMap::new();
        for (i, (k, v)) in fields.into_iter().enumerate() {
            if i != 0 {
                signer.update(b"&");
            }
            signer.update(k.as_bytes());
            signer.update(b"=");
            signer.update(v.as_bytes());
            headers.insert(k, sensitive(v)?);
        }
        signer.update(body);
        headers.insert(
            "x-param-sign",
            sensitive(&format!("{:x}", signer.finalize().into_bytes()))?,
        );
        headers.insert("accept", HeaderValue::from_static("application/json"));
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        let user_agent = match &c.user_agent {
            Some(agent) => agent.clone(),
            None => format!(
                "uu-transport/{} ({}; {})",
                c.version,
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
        };
        headers.insert(
            "user-agent",
            HeaderValue::from_str(&user_agent).map_err(|_| Error::InvalidConfig)?,
        );
        if !session.token.is_empty() {
            headers.insert(
                AUTHORIZATION,
                sensitive(&format!("Bearer {}", session.token))?,
            );
            headers.insert(
                COOKIE,
                sensitive(&format!(
                    "nrd_access_token={}; nrd_csrf_access_token={}",
                    session.token, session.csrf
                ))?,
            );
            headers.insert("x-csrf-token", sensitive(&session.csrf)?);
        }
        Ok(headers)
    }

    pub(crate) async fn post(
        &self,
        path: &str,
        body: Option<Value>,
        session: &Session,
    ) -> Result<Value, Error> {
        self.request(Method::POST, path, body, session).await
    }

    async fn request(
        &self,
        method: Method,
        target: &str,
        body: Option<Value>,
        session: &Session,
    ) -> Result<Value, Error> {
        let (path, query) = match target.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (target, None),
        };
        let mut url = self.origin.clone();
        url.set_path(path);
        url.set_query(query);
        if url.path() != path || url.query() != query {
            return Err(Error::InvalidRequest);
        }
        let body = body.map(|v| v.to_string().into_bytes()).unwrap_or_default();
        let headers = self.headers(&method, target, &body, session)?;
        let mut req = self.client.request(method, url).headers(headers).body(body);
        if path.starts_with("/api/v1/qrcode/") || path == "/api/v1/login/by_qrcode" {
            // The service long-polls the QR status and exchanges the confirmed
            // login on the same 60 s request window as the official clients.
            req = req.timeout(Duration::from_secs(60));
        }
        let (status, mut reply) = json_response(req).await?;
        match reply["code"].as_i64() {
            // A wallpaper update acknowledges the write without returning an object.
            Some(0) if status == StatusCode::OK && path == card::REPORT => Ok(Value::Null),
            Some(0) if status == StatusCode::OK && reply["data"].is_object() => {
                Ok(reply["data"].take())
            }
            Some(code) if code == i64::from(LOGIN_EXPIRED) => Err(Error::LoginRequired),
            Some(code) if code != 0 => Err(Error::Api(code)),
            _ => Err(Error::InvalidResponse),
        }
    }
}

/// In-process device and account operations for the configured HTTPS issuer.
pub struct Direct {
    api: Api,
    store: Store,
    device_name: Option<String>,
    loopback_only: bool,
}

/// Binds a room to the precise login used to request it. A late rejection
/// cannot clear a newer login, even if it is for the same account.
pub struct LoginLease<'a> {
    store: &'a Store,
    revision: String,
}

impl LoginLease<'_> {
    /// Fail if this login was replaced, revoked or has reached its local expiry.
    pub fn check(&self) -> Result<(), Error> {
        if self.store.authorized()?.revision != self.revision {
            return Err(Error::LoginRequired);
        }
        Ok(())
    }

    /// Record explicit account invalidation. Do not use for room-ticket expiry.
    pub fn expire(&self) -> Result<(), Error> {
        match self.store.authorized() {
            Ok(current) if current.revision == self.revision => self.store.expire(&current),
            Ok(_) | Err(Error::LoginRequired) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

impl Direct {
    /// Host of the configured HTTPS issuer for transport bootstrap, without
    /// URL syntax, a port, account state or application parameters.
    pub fn issuer_host(&self) -> &str {
        self.api
            .origin
            .host_str()
            .expect("validated HTTPS origin")
            .trim_matches(['[', ']'])
    }

    /// Validate the application and trust roots without contacting the issuer.
    /// Resolve relative paths with [DirectConfig::resolve] beforehand.
    pub fn new(config: DirectConfig, profile: &str, loopback_only: bool) -> Result<Self, Error> {
        if profile.trim().is_empty() {
            return Err(Error::InvalidConfig);
        }
        let (app, origin) = config.application(loopback_only)?;
        let binding = json!([origin.as_str(), profile, app.app_id, app.platform]).to_string();
        let store = match (config.state_file, config.state_dir) {
            (Some(path), _) => Store::new(path, binding),
            (None, Some(dir)) => Store::in_user_dir(&dir, profile, binding)?,
            (None, None) => Store::for_user(profile, binding)?,
        };
        // A viewer's machine sleeps and changes networks. A connection kept from
        // before is dead, and the limit on idle time does not count the sleep.
        let idle = if profile == "client" { 0 } else { usize::MAX };
        let client = http(config.api_ca.as_deref(), app.api_ca_pem.as_deref(), idle)?;
        Ok(Self {
            api: Api {
                app,
                origin,
                client,
            },
            store,
            device_name: config.device_name,
            loopback_only,
        })
    }

    /// Return the local authorization snapshot, not an online presence check.
    pub fn status(&self) -> Result<Status, Error> {
        self.store.status()
    }

    /// Register if necessary. Present each rendered QR and fixed progress
    /// notice only to the operator. The callback may cancel; only a confirmed
    /// exchange replaces the account.
    pub async fn login(
        &self,
        event: &mut (dyn FnMut(LoginEvent<'_>) -> Result<(), Error> + Send),
    ) -> Result<Status, Error> {
        let c = &self.api.app;
        timeout(
            LOGIN_TIMEOUT,
            enrollment::login(
                &self.api,
                &self.store,
                &c.registration_path,
                self.device_name.as_deref(),
                event,
            ),
        )
        .await
        .map_err(|_| Error::Timeout)?
    }

    async fn account(
        &self,
        session: &Session,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, Error> {
        let result = self.api.request(method, path, body, session).await;
        if matches!(result, Err(Error::LoginRequired)) {
            self.store.expire(session)?;
        }
        result
    }

    /// List bound and shared devices visible to the current account, without this one.
    pub async fn devices(&self) -> Result<Vec<Device>, Error> {
        let session = self.store.authorized()?;
        let data = self
            .account(&session, Method::GET, "/api/v1/device/list", None)
            .await?;
        devices(&data)
    }

    /// The current login, to notice when it ends or another one replaces it.
    pub fn lease(&self) -> Result<LoginLease<'_>, Error> {
        Ok(LoginLease {
            store: &self.store,
            revision: self.store.authorized()?.revision,
        })
    }

    /// Drop the login saved by this installation. Running sessions end once
    /// they check their lease. Nothing is sent to the account service, and
    /// the device stays registered with the account.
    pub fn sign_out(&self) -> Result<(), Error> {
        self.store.sign_out()
    }

    /// Path of this installation's account record, even before first login.
    pub fn state_file(&self) -> &Path {
        self.store.path()
    }

    /// Prepare a private directory for a headless daemon waiting for login.
    pub fn prepare_state(&self) -> Result<(), Error> {
        self.store.prepare()
    }

    /// Create this host's room. Keep the returned login lease under
    /// observation until the room is closed.
    pub async fn room(&self) -> Result<(Room, LoginLease<'_>), Error> {
        let session = self.store.authorized()?;
        self.admission(&session, "/api/v1/room/create", json!({}))
            .await
    }

    /// Join the room of another device as its viewer. The service refuses
    /// while that device is offline or has not published its room yet.
    pub async fn join(&self, device: &str) -> Result<(Room, Controller, LoginLease<'_>), Error> {
        let session = self.store.authorized()?;
        if device == session.device_id {
            return Err(Error::InvalidRequest);
        }
        let (room, lease) = self
            .admission(&session, &join_path(device)?, json!({"force_join":false}))
            .await?;
        let controller = Controller {
            device_id: session.device_id,
            version: self.api.app.version.clone(),
        };
        Ok((room, controller, lease))
    }

    async fn admission(
        &self,
        session: &Session,
        path: &str,
        body: Value,
    ) -> Result<(Room, LoginLease<'_>), Error> {
        let data = self
            .account(session, Method::POST, path, Some(body))
            .await?;
        let token = data["token"]
            .as_str()
            .filter(|v| !v.is_empty())
            .ok_or(Error::InvalidResponse)?
            .into();
        let mut signaling_list = Vec::new();
        if let Some(server) = data["signaling_server"].as_str().filter(|s| !s.is_empty()) {
            signaling_list.push(server.to_owned());
        }
        if let Some(servers) = data["signaling_list"].as_array() {
            for server in servers {
                let name = server
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or(Error::InvalidResponse)?;
                if !signaling_list.iter().any(|s| s == name) {
                    signaling_list.push(name.to_owned());
                }
            }
        }
        if signaling_list.is_empty() {
            return Err(Error::InvalidResponse);
        }
        let lease = LoginLease {
            store: &self.store,
            revision: session.revision.clone(),
        };
        lease.check()?;
        Ok((
            Room {
                signaling_list,
                token,
                ws_connect_timeout_ms: data["ws_connect_timeout_ms"].as_u64().unwrap_or_default(),
            },
            lease,
        ))
    }
}

// The ID is opaque account data and must stay a single path segment.
fn join_path(id: &str) -> Result<String, Error> {
    if matches!(id, "" | "." | "..") {
        return Err(Error::InvalidRequest);
    }
    let mut path = String::from("/api/v1/room/join/by_device/");
    for b in id.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            path.push(b as char);
        } else {
            path.push_str(&format!("%{b:02X}"));
        }
    }
    Ok(path)
}

fn devices(data: &Value) -> Result<Vec<Device>, Error> {
    let mut out = Vec::new();
    let mut listed = false;
    for key in ["my_binded_devices", "others_shared_devices"] {
        if data[key].is_null() {
            continue;
        }
        listed = true;
        for entry in data[key].as_array().ok_or(Error::InvalidResponse)? {
            let id = entry["device_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or(Error::InvalidResponse)?;
            // The name is free text from the account, not an identity.
            let name = entry["alias"]
                .as_str()
                .map(|name| name.chars().filter(|c| !c.is_control()).take(64).collect())
                .map(|name: String| name.trim().to_owned())
                .filter(|name| !name.is_empty());
            out.push(Device {
                id: id.to_owned(),
                name,
                online: entry["status"].as_str() == Some("CONNECTED"),
            });
        }
    }
    if listed {
        Ok(out)
    } else {
        Err(Error::InvalidResponse)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    use tokio_rustls::TlsAcceptor;

    /// An HTTPS endpoint whose own certificate, written to `root`, is its only trust.
    async fn endpoint(root: &Path) -> (TlsAcceptor, TcpListener, Url) {
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        fs::write(root, cert.cert.pem()).unwrap();
        let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()).into(),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Url::parse(&format!("https://{}", listener.local_addr().unwrap())).unwrap();
        (TlsAcceptor::from(Arc::new(tls)), listener, origin)
    }

    #[tokio::test]
    async fn only_the_host_keeps_an_account_connection_for_its_next_request() {
        for (profile, expected) in [("host", 1), ("client", 2)] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("ca.pem");
            let (acceptor, listener, origin) = endpoint(&root).await;
            let config = json!({
                "api_base": origin.as_str(),
                "api_ca": root,
                "state_file": dir.path().join("state"),
            });
            let config = serde_json::from_value(config).unwrap();
            let direct = Direct::new(config, profile, true).unwrap();
            let login = direct.store.begin().unwrap();
            let connections = AtomicUsize::new(0);
            // Leaves every connection open, as HTTP/1.1 does by default.
            let server = async {
                loop {
                    let (socket, _) = listener.accept().await.unwrap();
                    connections.fetch_add(1, Ordering::Relaxed);
                    let mut socket = acceptor.accept(socket).await.unwrap();
                    tokio::spawn(async move {
                        let mut request = Vec::new();
                        while let Ok(byte) = socket.read_u8().await {
                            request.push(byte);
                            if request.ends_with(b"\r\n\r\n") {
                                request.clear();
                                let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n{\"code\":0,\"data\":{}}";
                                socket.write_all(reply).await.unwrap();
                                socket.flush().await.unwrap();
                            }
                        }
                    });
                }
            };
            let requests = async {
                for _ in 0..2 {
                    let reply = direct.api.post("/enroll", None, &login.session).await;
                    assert_eq!(reply, Ok(json!({})));
                    // The pool takes the connection back in the background.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            timeout(Duration::from_secs(5), async {
                tokio::select! { _ = server => unreachable!(), _ = requests => {} }
            })
            .await
            .unwrap();
            assert_eq!(connections.load(Ordering::Relaxed), expected, "{profile}");
        }
    }

    #[tokio::test]
    async fn only_a_trusted_origin_receives_the_request_and_redirects_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ca.pem");
        let (acceptor, listener, origin) = endpoint(&root).await;
        let store = Store::new(dir.path().join("state"), "test".into());
        let login = store.begin().unwrap();
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            assert!(acceptor.accept(socket).await.is_err());
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = acceptor.accept(socket).await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            assert!(request.starts_with(b"POST /enroll HTTP/1.1\r\n"));
            socket.write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /wrong\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            socket.shutdown().await.unwrap();
        };
        let client = async {
            for (ca, expected) in [
                (None, Error::Unavailable),
                (Some(root.as_path()), Error::Denied),
            ] {
                let api = Api {
                    app: serde_json::from_str(include_str!("loopback.json")).unwrap(),
                    origin: origin.clone(),
                    client: http(ca, None, 0).unwrap(),
                };
                assert_eq!(
                    api.post("/enroll", None, &login.session).await,
                    Err(expected)
                );
            }
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(server, client)
        })
        .await
        .unwrap();
    }

    #[test]
    fn official_application_headers_and_signature_match_the_service_contract() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("state"), "test".into());
        let login = store.begin().unwrap();
        let app: Application = serde_json::from_str(include_str!("netease.json")).unwrap();
        let origin = Url::parse("https://api.nrd.nie.163.com/").unwrap();
        let api = Api {
            app,
            origin,
            client: http(None, None, 0).unwrap(),
        };
        let body = br#"{"name":"test"}"#;
        let headers = api
            .headers(
                &Method::POST,
                "/api/v1/device/windows/init",
                body,
                &login.session,
            )
            .unwrap();
        for (key, value) in [
            ("x-param-plat", "1"),
            ("x-param-vn", "4.50.0.6652"),
            ("x-param-vc", "6652"),
            ("x-param-pkgn", "com.netease.gameviewer"),
            ("x-param-chn", "gwqd"),
            ("x-param-lang", "zh-CN"),
            ("x-param-cnt", "CN"),
            (
                "user-agent",
                "UURemote/4.50.0 (Windows NT 10.0; Win64; x64)",
            ),
        ] {
            assert_eq!(headers[key], value);
        }
        let mut fields: BTreeMap<String, String> = headers
            .iter()
            .filter_map(|(k, v)| {
                let key = k.as_str();
                (key.starts_with("x-param-") && key != "x-param-sign")
                    .then(|| (key.to_owned(), v.to_str().unwrap().to_owned()))
            })
            .collect();
        assert_eq!(fields.len(), 10);
        let signed = fields
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        let mut mac = Hmac::<Sha256>::new_from_slice(app_key().as_bytes()).unwrap();
        mac.update(b"POST/api/v1/device/windows/init");
        mac.update(signed.as_bytes());
        mac.update(body);
        assert_eq!(
            headers["x-param-sign"],
            format!("{:x}", mac.finalize().into_bytes())
        );
        fields.clear();
        assert!(headers.contains_key("accept") && headers.contains_key("content-type"));
    }

    fn app_key() -> &'static str {
        // Parsed independently from the embedded profile to avoid testing the
        // signer against its own input without a known service constant.
        "alWiSzXZTLu3WfFnw13uBru3"
    }

    #[test]
    fn device_id_is_exactly_one_opaque_path_segment() {
        for id in ["", ".", ".."] {
            assert_eq!(join_path(id), Err(Error::InvalidRequest));
        }
        let path = join_path("a/b%?#猫").unwrap();
        assert_eq!(path, "/api/v1/room/join/by_device/a%2Fb%25%3F%23%E7%8C%AB");
        let mut url = Url::parse("https://issuer.invalid/").unwrap();
        url.set_path(&path);
        assert_eq!(url.path(), path);
        assert!(url.query().is_none() && url.fragment().is_none());
    }

    #[test]
    fn discover_bound_and_shared_devices_without_exposing_other_metadata() {
        let data = json!({
            "my_binded_devices":[{"device_id":"private","status":"DISCONNECTED","user_name":"hidden"}],
            "others_shared_devices":[
                {"device_id":"shared","status":"CONNECTED","token":"hidden","alias":"  "},
                {"device_id":"named","status":"CONNECTED","alias":" Linux\n\u{1b}[31mHome "}
            ]
        });
        let result = serde_json::to_value(devices(&data).unwrap()).unwrap();
        assert_eq!(
            result,
            json!([{"id":"private","online":false},{"id":"shared","online":true},
                   {"id":"named","name":"Linux[31mHome","online":true}])
        );
        assert!(
            devices(&json!({"my_binded_devices":[]}))
                .unwrap()
                .is_empty()
        );
        for bad in [
            json!({}),
            json!({"my_binded_devices":{}}),
            json!({"others_shared_devices":[{}]}),
        ] {
            assert_eq!(devices(&bad), Err(Error::InvalidResponse));
        }
    }

    #[test]
    fn a_rejected_room_expires_only_the_corresponding_account_revision() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("id"), "test".into());
        let login = || {
            let mut attempt = store.begin().unwrap();
            if attempt.session.device_id.is_empty() {
                attempt.registered("client".into()).unwrap();
            }
            attempt
                .confirm("same-user".into(), "test".into(), "claim".into(), None)
                .unwrap();
            LoginLease {
                store: &store,
                revision: store.authorized().unwrap().revision,
            }
        };
        let first = login();
        first.check().unwrap();
        let second = login();
        assert_eq!(first.check(), Err(Error::LoginRequired));
        first.expire().unwrap();
        second.check().unwrap();
        second.expire().unwrap();
        assert_eq!(second.check(), Err(Error::LoginRequired));
        assert_eq!(store.status().unwrap().state, crate::State::Expired);
    }
}
