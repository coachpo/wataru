// SPDX-License-Identifier: GPL-3.0-or-later

//! The host's device-list background is an account setting, not a media stream.

use super::{Direct, LoginLease, field, json_response, sensitive};
use crate::{Error, RPC_TIMEOUT, application::https_url, store::Session};
use reqwest::{Client, Method, StatusCode, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs::File, os::unix::fs::FileExt, time::Duration};
use tokio::time::{sleep, timeout};

const NOTICE: &[u8] = include_bytes!("../../assets/port-mapping.png");
const FILE_GRANT: &str = "/api/v1/tool/fp/token?filetype=1";
pub(super) const REPORT: &str = "/api/v1/device/wallpaper";

// Keep the lock on the receipt itself until the account service acknowledges
// publication. Neither the file token nor the download URL belongs on disk.
struct PendingCard {
    receipt: File,
    digest: String,
}

impl PendingCard {
    async fn acquire(lease: &LoginLease<'_>, session: &Session) -> Result<Option<Self>, Error> {
        let receipt = loop {
            if let Some(file) = lease.store.claim_card()? {
                break file;
            }
            sleep(Duration::from_millis(250)).await;
            lease.check()?;
        };

        // A new login revision alone does not change the device card.
        let mut hash = Sha256::new();
        hash.update(json!([session.client_id, session.device_id, session.user_id]).to_string());
        hash.update(NOTICE);
        let digest = format!("{:x}", hash.finalize());
        let mut saved = [0; 64];
        if receipt.read_exact_at(&mut saved, 0).is_ok() && digest.as_bytes() == saved {
            return Ok(None);
        }
        Ok(Some(Self { receipt, digest }))
    }

    fn confirm(self) -> Result<(), Error> {
        self.receipt
            .write_all_at(self.digest.as_bytes(), 0)
            .map_err(|_| Error::Storage)
    }
}

// File requests use only the grant, never account headers or account error codes.
async fn upload(client: &Client, grant: &Value, local: bool) -> Result<String, Error> {
    let token = sensitive(field(grant, "token")?)?;
    let endpoint = https_url(field(grant, "req_url")?, local).ok_or(Error::InvalidResponse)?;
    let limit = grant["max_size"].as_u64().unwrap_or_default();
    if limit != 0 && (NOTICE.len() as u64) > limit {
        return Err(Error::Denied);
    }
    let request = client
        .post(endpoint)
        .header(header::CONTENT_TYPE, "image/png")
        .header(header::AUTHORIZATION, token)
        .body(NOTICE);
    let (status, response) = json_response(request).await?;
    if status != StatusCode::OK {
        return Err(Error::Denied);
    }
    let location = field(&response, "url")?;
    https_url(location, local).ok_or(Error::InvalidResponse)?;
    Ok(location.to_owned())
}

impl Direct {
    /// Publish the built-in host notice once per device, account and image.
    /// Lock contention and all three HTTPS calls share a single RPC deadline.
    pub async fn sync_host_card(&self) -> Result<(), Error> {
        timeout(RPC_TIMEOUT, async {
            let session = self.store.authorized()?;
            let lease = LoginLease {
                store: &self.store,
                revision: session.revision.clone(),
            };
            let Some(card) = PendingCard::acquire(&lease, &session).await? else {
                return Ok(());
            };

            let grant = self
                .account(&session, Method::GET, FILE_GRANT, None)
                .await?;
            lease.check()?;
            let location = upload(&self.api.client, &grant, self.loopback_only).await?;
            lease.check()?;
            let report = json!({ "wallpaper_url": location });
            self.account(&session, Method::POST, REPORT, Some(report))
                .await?;
            lease.check()?;
            card.confirm()
        })
        .await
        .map_err(|_| Error::Timeout)?
    }
}
