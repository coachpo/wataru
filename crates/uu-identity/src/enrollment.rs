// SPDX-License-Identifier: GPL-3.0-or-later

//! Explicit device enrollment and QR authorization. Only an unregistered
//! installation needs the hardware summary. No display or background sign-in.

use crate::{
    Error, LoginEvent, Progress, Status,
    api::{Api, field},
    registration,
    store::{Session, Store},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use qrcode::{Color, QrCode, render::unicode::Dense1x2};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

const QR_EXPIRED: i64 = 1190;
const REFRESH_DELAY: Duration = Duration::from_millis(350);

// The service's authenticated login response grants access, never a locally
// decoded claim. CSRF is needed by subsequent requests; exp can only shorten
// the cached lifetime when the token carries one. A server rejection always
// wins over a future exp.
#[derive(Deserialize)]
struct Claims {
    csrf: String,
    exp: Option<u64>,
}

fn claims(token: &str) -> Result<Claims, Error> {
    let payload = token.split('.').nth(1).ok_or(Error::InvalidResponse)?;
    let data = URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .map_err(|_| Error::InvalidResponse)?;
    let value: Value = serde_json::from_slice(&data).map_err(|_| Error::InvalidResponse)?;
    let csrf = value
        .get("csrf")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or(Error::InvalidResponse)?
        .to_owned();
    // Access tokens observed from the service carry no expiry claim; if one is
    // present, only a numeric seconds value shortens the local lifetime.
    let exp = value.get("exp").and_then(Value::as_u64);
    Ok(Claims { csrf, exp })
}

struct Challenge<'a> {
    url: &'a str,
    ticket: &'a str,
}

impl<'a> Challenge<'a> {
    fn parse(data: &'a Value) -> Result<Self, Error> {
        // The API can return both fields with different scopes. An explicitly
        // invalid status ticket must never silently select the other value.
        let key = if data.get("status_query_ticket").is_some() {
            "status_query_ticket"
        } else {
            "token"
        };
        Ok(Self {
            url: field(data, "qrcode_jump_url")?,
            ticket: field(data, key)?,
        })
    }

    fn code(&self) -> Result<Qr, Error> {
        let code = QrCode::new(self.url.as_bytes()).map_err(|_| Error::InvalidResponse)?;
        Ok(Qr(code))
    }
}

/// A login challenge for the operator's screen. Whoever scans it can sign in,
/// so it must not reach a log, a file or a command line.
pub struct Qr(QrCode);

impl Qr {
    /// Unicode blocks with a quiet zone, for light text on a dark terminal.
    pub fn terminal(&self) -> String {
        self.0
            .render::<Dense1x2>()
            .quiet_zone(true)
            .dark_color(Dense1x2::Light)
            .light_color(Dense1x2::Dark)
            .build()
    }

    pub fn width(&self) -> usize {
        self.0.width()
    }

    /// Row-major modules without a quiet zone. True is dark.
    pub fn modules(&self) -> impl Iterator<Item = bool> {
        self.0.to_colors().into_iter().map(|c| c == Color::Dark)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Next {
    Poll(i64),
    Renew(Duration),
    Confirm,
}

fn next(reply: &Value) -> Result<Next, Error> {
    match reply.get("status").and_then(Value::as_i64) {
        Some(1) => Ok(Next::Poll(1)),
        Some(2) => Ok(Next::Poll(2)),
        Some(0) => Ok(Next::Renew(REFRESH_DELAY)),
        Some(3) => Ok(Next::Renew(Duration::ZERO)),
        Some(4) => Ok(Next::Confirm),
        _ => Err(Error::InvalidResponse),
    }
}

/// Show only a rendered QR and fixed progress notices to the invoking user.
/// Cancelled or failed scans keep the registered installation but do not
/// replace the previous account.
pub(crate) async fn login(
    api: &Api,
    store: &Store,
    registration_path: &str,
    device_name: Option<&str>,
    event: &mut (dyn FnMut(LoginEvent<'_>) -> Result<(), Error> + Send),
) -> Result<Status, Error> {
    flow(
        async |path, body, session| api.post(path, body, session).await,
        store,
        registration_path,
        device_name,
        event,
    )
    .await
}

async fn flow(
    mut post: impl AsyncFnMut(&str, Option<Value>, &Session) -> Result<Value, Error>,
    store: &Store,
    registration_path: &str,
    device_name: Option<&str>,
    event: &mut (dyn FnMut(LoginEvent<'_>) -> Result<(), Error> + Send),
) -> Result<Status, Error> {
    let mut attempt = store.begin()?;
    if attempt.session.device_id.is_empty() {
        let name = device_name
            .map(str::to_owned)
            .unwrap_or_else(|| attempt.default_name());
        let details = registration::details(&attempt.session, name);
        let session = &attempt.session;
        let result = post(registration_path, Some(details), session).await?;
        attempt.registered(field(&result, "device_id")?.to_owned())?;
    }

    let session = &attempt.session;
    loop {
        let data = post("/api/v1/qrcode/gen/login", None, session).await?;
        let qr = Challenge::parse(&data)?;
        event(LoginEvent::Qr(&qr.code()?))?;
        let mut status = 1;
        let mut regenerate = false;
        while !regenerate {
            let query = json!({
                "token":qr.ticket, "qrcode_jump_url":qr.url, "login_status":status
            });
            let reply = match post("/api/v1/qrcode/login/status", Some(query), session).await {
                Ok(reply) => reply,
                Err(Error::Api(QR_EXPIRED)) => {
                    event(LoginEvent::Progress(Progress::Expired))?;
                    regenerate = true;
                    continue;
                }
                // The long poll times out or a transient service failure says
                // nothing about scan confirmation or expiry. The official
                // client refreshes the challenge instead of signing in or
                // failing the active login attempt.
                Err(Error::Timeout) | Err(Error::Unavailable) => {
                    event(LoginEvent::Progress(Progress::Interrupted))?;
                    tokio::time::sleep(REFRESH_DELAY).await;
                    regenerate = true;
                    continue;
                }
                Err(error) => return Err(error),
            };
            match next(&reply)? {
                Next::Poll(new) => {
                    if new == 2 && status != 2 {
                        event(LoginEvent::Progress(Progress::Scanned))?;
                    } else if new == 1 && status != 1 {
                        event(LoginEvent::Progress(Progress::Waiting))?;
                    }
                    status = new;
                }
                Next::Renew(delay) => {
                    if delay.is_zero() {
                        event(LoginEvent::Progress(Progress::Expired))?;
                    } else {
                        tokio::time::sleep(delay).await;
                    }
                    regenerate = true;
                }
                Next::Confirm => {
                    event(LoginEvent::Progress(Progress::Confirmed))?;
                    let body = json!({"token":qr.ticket,"qrcode_jump_url":qr.url});
                    let result = post("/api/v1/login/by_qrcode", Some(body), session).await?;
                    let user = field(&result, "user_id")?;
                    let token = field(&result, "token")?;
                    let claims = claims(token)?;
                    return attempt.confirm(user.into(), token.into(), claims.csrf, claims.exp);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal_event(event: LoginEvent<'_>, shown: &mut Vec<String>) -> Result<(), Error> {
        match event {
            LoginEvent::Qr(qr) => shown.push(qr.terminal()),
            LoginEvent::Progress(_) => {}
        }
        Ok(())
    }

    #[test]
    fn only_a_confirmed_state_finishes_the_exchange() {
        assert_eq!(next(&json!({"status":1})), Ok(Next::Poll(1)));
        assert_eq!(next(&json!({"status":2})), Ok(Next::Poll(2)));
        assert_eq!(next(&json!({"status":3})), Ok(Next::Renew(Duration::ZERO)));
        assert_eq!(
            next(&json!({"status":0})),
            Ok(Next::Renew(Duration::from_millis(350)))
        );
        assert_eq!(next(&json!({"status":4})), Ok(Next::Confirm));
        for response in [json!({"status":-1}), json!({"status":"4"}), Value::Null] {
            assert_eq!(next(&response), Err(Error::InvalidResponse));
        }
    }

    #[test]
    fn challenge_uses_status_ticket_and_renders_without_exposing_text() {
        let mut response = json!({
            "qrcode_jump_url":"https://example.invalid/synthetic-login",
            "status_query_ticket":"poll-only",
            "token":"other-context",
        });
        let qr = Challenge::parse(&response).unwrap();
        assert_eq!(qr.ticket, "poll-only");
        let code = qr.code().unwrap();
        let text = code.terminal();
        assert!(text.lines().count() > 10);
        assert!(!text.contains(qr.url) && !text.contains(qr.ticket));
        // The same modules a terminal shows, without its quiet zone: the
        // finder pattern's outer row, then the light separator.
        let modules = code.modules().collect::<Vec<_>>();
        assert_eq!(modules.len(), code.width() * code.width());
        assert_eq!(
            modules[..8],
            [true, true, true, true, true, true, true, false]
        );
        assert!(modules[code.width()] && !modules[code.width() + 1]);
        response["status_query_ticket"] = Value::Null;
        assert!(matches!(
            Challenge::parse(&response),
            Err(Error::InvalidResponse)
        ));
        response
            .as_object_mut()
            .unwrap()
            .remove("status_query_ticket");
        assert_eq!(Challenge::parse(&response).unwrap().ticket, "other-context");
    }

    #[test]
    fn partial_response_does_not_authorize_an_account() {
        let wrap =
            |value: Value| format!("header.{}.test", URL_SAFE_NO_PAD.encode(value.to_string()));
        let parsed = claims(&wrap(json!({"csrf":"claim","exp":123}))).unwrap();
        assert_eq!(parsed.csrf, "claim");
        assert_eq!(parsed.exp, Some(123));
        assert_eq!(claims(&wrap(json!({"csrf":"claim"}))).unwrap().exp, None);
        // The service token currently has no exp; a malformed optional value
        // must not block a valid csrf grant.
        assert_eq!(
            claims(&wrap(json!({"csrf":"claim","exp":"unknown"})))
                .unwrap()
                .exp,
            None
        );
        for bad in [
            "invalid".into(),
            wrap(json!({"csrf":""})),
            wrap(json!({"csrf":"  "})),
            wrap(json!({"exp":1})),
        ] {
            assert!(matches!(claims(&bad), Err(Error::InvalidResponse)));
        }
    }

    #[tokio::test]
    async fn failed_registration_is_not_replayed_and_explicit_retry_keeps_the_same_installation() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("id"), "synthetic".into());
        let mut first = None;
        let failure = flow(
            async |path, body, _| {
                assert_eq!(path, "/enroll");
                assert!(
                    first.replace(body.unwrap()).is_none(),
                    "implicit registration retry"
                );
                Err(Error::Unavailable)
            },
            &store,
            "/enroll",
            None,
            &mut |_| panic!("QR before registration"),
        )
        .await;
        assert_eq!(failure, Err(Error::Unavailable));
        assert_eq!(store.status().unwrap().state, crate::State::LoginRequired);
        let expected = first.unwrap();
        let mut calls = Vec::new();
        let retry = flow(
            async |path, body, session| {
                calls.push(path.to_owned());
                match path {
                    "/enroll" => {
                        assert_eq!(body.as_ref(), Some(&expected));
                        assert!(session.device_id.is_empty());
                        Ok(json!({"device_id":"test-device"}))
                    }
                    "/api/v1/qrcode/gen/login" => {
                        assert_eq!(session.device_id, "test-device");
                        Err(Error::Timeout)
                    }
                    _ => panic!("cannot exchange an unconfirmed challenge"),
                }
            },
            &store,
            "/enroll",
            None,
            &mut |_| Ok(()),
        )
        .await;
        assert_eq!(retry, Err(Error::Timeout));
        assert_eq!(calls, ["/enroll", "/api/v1/qrcode/gen/login"]);
        assert_eq!(store.begin().unwrap().session.device_id, "test-device");
    }

    #[tokio::test]
    async fn cancellation_keeps_registration_and_never_uses_an_unconfirmed_grant() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("account.json"), "synthetic".into());
        let mut calls = vec![];
        let result = flow(
            async |path, body, session| {
                calls.push(path.to_owned());
                match path {
                    "/enroll" => {
                        let device = body.unwrap();
                        let fields = device.as_object().unwrap();
                        assert_eq!(fields.len(), 11);
                        assert!(device["os"].as_str().is_some_and(|s| !s.is_empty()));
                        assert!(device["base_board"].as_str().is_some_and(|s| !s.is_empty()));
                        assert!(device["cpu"].as_str().is_some_and(|s| !s.is_empty()));
                        assert!(device["video"].as_array().is_some_and(|v| !v.is_empty()));
                        assert!(device["mac"].is_string());
                        assert!(device["memory"].is_u64());
                        assert_eq!(device["screen"], "1920x1080");
                        assert_eq!(device["client_id"], session.client_id);
                        assert_eq!(device["system_id"], session.system_id);
                        assert_eq!(device["machine_guid"], session.machine_guid);
                        Ok(json!({"device_id":"test-device"}))
                    }
                    "/api/v1/qrcode/gen/login" => {
                        assert_eq!(session.device_id, "test-device");
                        assert!(body.is_none());
                        Ok(json!({
                            "qrcode_jump_url":"https://example.invalid/fixture",
                            "status_query_ticket":"poll"
                        }))
                    }
                    _ => panic!("must not poll or exchange a cancelled QR"),
                }
            },
            &store,
            "/enroll",
            Some("test"),
            &mut |event| match event {
                LoginEvent::Qr(_) => Err(Error::Cancelled),
                LoginEvent::Progress(_) => Ok(()),
            },
        )
        .await;
        assert_eq!(result, Err(Error::Cancelled));
        assert_eq!(calls, ["/enroll", "/api/v1/qrcode/gen/login"]);
        assert_eq!(store.status().unwrap().state, crate::State::LoginRequired);
        assert_eq!(store.begin().unwrap().session.device_id, "test-device");
    }

    #[tokio::test]
    async fn failed_poll_does_not_exchange_or_reuse_account_and_does_not_replay() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("account.json"), "synthetic".into());
        let mut first = store.begin().unwrap();
        first.registered("existing".into()).unwrap();
        first
            .confirm("u1".into(), "old".into(), "claim".into(), None)
            .unwrap();
        let mut polls = 0;
        let mut generations = 0;
        let result = flow(
            async |path, body, session| {
                assert!(
                    session.token.is_empty()
                        && session.csrf.is_empty()
                        && session.user_id.is_empty()
                );
                assert_eq!(session.device_id, "existing");
                match path {
                    "/api/v1/qrcode/gen/login" => {
                        generations += 1;
                        if generations > 1 {
                            return Err(Error::Timeout);
                        }
                        Ok(json!({
                            "qrcode_jump_url":"https://example.invalid/fixture",
                            "status_query_ticket":"poll",
                            "token":"other"
                        }))
                    }
                    "/api/v1/qrcode/login/status" => {
                        polls += 1;
                        let body = body.unwrap();
                        assert_eq!(body["token"], "poll");
                        assert_eq!(body["login_status"], polls);
                        match polls {
                            1 => Ok(json!({"status":2})),
                            2 => Err(Error::Timeout),
                            _ => panic!("a timeout is not QR expiry"),
                        }
                    }
                    _ => panic!("must not register again or complete an unconfirmed login"),
                }
            },
            &store,
            "/enroll",
            Some("test"),
            &mut |_| Ok(()),
        )
        .await;
        assert_eq!(result, Err(Error::Timeout));
        assert_eq!(polls, 2);
        assert_eq!(generations, 2);
        assert_eq!(store.authorized().unwrap().user_id, "u1");
    }

    #[tokio::test(start_paused = true)]
    async fn renewed_qr_restarts_polling_and_exchanges_only_the_confirmed_ticket() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("account.json"), "synthetic".into());
        let mut generation = 0;
        let mut shown = vec![];
        let token = format!(
            "head.{}.test",
            URL_SAFE_NO_PAD.encode(br#"{"csrf":"confirmed"}"#)
        );
        let result = flow(
            async |path, body, _| match path {
                "/enroll" => Ok(json!({"device_id":"test-device"})),
                "/api/v1/qrcode/gen/login" => {
                    generation += 1;
                    Ok(json!({
                        "qrcode_jump_url":format!("https://example.invalid/{generation}"),
                        "status_query_ticket":format!("ticket-{generation}")
                    }))
                }
                "/api/v1/qrcode/login/status" => {
                    let body = body.unwrap();
                    assert_eq!(body["token"], format!("ticket-{generation}"));
                    assert_eq!(body["login_status"], 1);
                    Ok(json!({"status":if generation==1 {3} else {4}}))
                }
                "/api/v1/login/by_qrcode" => {
                    assert_eq!(
                        body.unwrap(),
                        json!({
                            "token":"ticket-2",
                            "qrcode_jump_url":"https://example.invalid/2"
                        })
                    );
                    Ok(json!({"user_id":"account","token":token}))
                }
                _ => panic!("unexpected request"),
            },
            &store,
            "/enroll",
            Some("test"),
            &mut |event| terminal_event(event, &mut shown),
        )
        .await
        .unwrap();
        assert_eq!(shown.len(), 2);
        assert_ne!(shown[0], shown[1]);
        assert_eq!(result.state, crate::State::Authorized);
        assert_eq!(store.authorized().unwrap().csrf, "confirmed");
    }

    #[tokio::test(start_paused = true)]
    async fn expired_or_interrupted_status_poll_regenerates_without_exchanging() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("account.json"), "synthetic".into());
        let mut generation = 0;
        let mut status_calls = 0;
        let mut notices = vec![];
        let result = flow(
            async |path, _body, _| match path {
                "/enroll" => Ok(json!({"device_id":"test-device"})),
                "/api/v1/qrcode/gen/login" => {
                    generation += 1;
                    if generation >= 2 {
                        return Err(Error::Timeout);
                    }
                    Ok(json!({
                        "qrcode_jump_url":"https://example.invalid/expired",
                        "status_query_ticket":"ticket"
                    }))
                }
                "/api/v1/qrcode/login/status" => {
                    status_calls += 1;
                    if status_calls == 1 {
                        Err(Error::Api(QR_EXPIRED))
                    } else {
                        panic!("must not keep polling an expired challenge")
                    }
                }
                _ => panic!("must not exchange an unconfirmed ticket"),
            },
            &store,
            "/enroll",
            Some("test"),
            &mut |event| {
                if let LoginEvent::Progress(progress) = event {
                    notices.push(progress);
                }
                Ok(())
            },
        )
        .await;
        assert_eq!(result, Err(Error::Timeout));
        assert_eq!(generation, 2);
        assert_eq!(status_calls, 1);
        assert_eq!(notices, [Progress::Expired]);
        assert_eq!(store.status().unwrap().state, crate::State::LoginRequired);
    }
}
