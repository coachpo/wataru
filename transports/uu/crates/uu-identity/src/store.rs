// SPDX-License-Identifier: GPL-3.0-or-later
//! Device identity belongs to one installation/profile and one issuing service.
//! Read snapshots without holding a lock across network requests.

use crate::{Error, State, Status};
use serde::{Deserialize, Serialize};
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tempfile::NamedTempFile;
use uuid::Uuid;

// This record contains login material. Do not derive Debug or expose it in status.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Session {
    binding: String,
    pub client_id: String,
    pub system_id: String,
    pub machine_guid: String,
    pub device_id: String,
    pub user_id: String,
    pub token: String,
    pub csrf: String,
    expires_at: Option<u64>,
    expired: bool,
    pub(crate) revision: String,
}

impl Session {
    fn new(binding: &str) -> Self {
        Self {
            binding: binding.into(),
            client_id: Uuid::new_v4().to_string(),
            system_id: Uuid::new_v4().to_string().to_uppercase(),
            machine_guid: Uuid::new_v4().to_string(),
            device_id: String::new(),
            user_id: String::new(),
            token: String::new(),
            csrf: String::new(),
            expires_at: None,
            expired: false,
            revision: String::new(),
        }
    }

    fn state(&self) -> State {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        if self.expired || self.expires_at.is_some_and(|exp| now.as_secs() >= exp) {
            State::Expired
        } else if self.token.is_empty() {
            State::LoginRequired
        } else {
            State::Authorized
        }
    }

    fn forget_account(&mut self) {
        self.token.clear();
        self.user_id.clear();
        self.csrf.clear();
        self.expires_at = None;
    }
}

#[derive(Clone)]
pub(crate) struct Store {
    path: PathBuf,
    binding: String,
    default_role: Option<&'static str>,
}

// A service and its SSH login can run in different working directories.
// Never look for authorization in the current directory or another app's files.
fn state_root(xdg: Option<PathBuf>, home: Option<PathBuf>) -> Result<PathBuf, Error> {
    let base = xdg
        .filter(|p| p.is_absolute())
        .or_else(|| {
            home.filter(|p| p.is_absolute())
                .map(|p| p.join(".local/state"))
        })
        .ok_or(Error::Storage)?;
    Ok(base.join("wataru-uu"))
}

/// Serialize user-initiated logins, but let a running daemon invalidate its
/// old account while a fresh QR code is awaiting confirmation.
pub(crate) struct Enrollment<'a> {
    store: &'a Store,
    _claim: File,
    pub session: Session,
}

impl Store {
    pub fn new(path: PathBuf, binding: String) -> Self {
        Self {
            path,
            binding,
            default_role: None,
        }
    }

    pub fn for_user(profile: &str, binding: String) -> Result<Self, Error> {
        let dir = state_root(
            std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
            std::env::var_os("HOME").map(PathBuf::from),
        )?;
        Self::in_user_dir(&dir, profile, binding)
    }

    pub fn in_user_dir(dir: &Path, profile: &str, binding: String) -> Result<Self, Error> {
        let role = match profile {
            "host" => "host",
            "client" => "client",
            _ => return Err(Error::InvalidConfig),
        };
        Ok(Self {
            path: dir.join(format!("{role}.account.json")),
            binding,
            default_role: Some(role),
        })
    }

    fn check_directory(&self) -> Result<(), Error> {
        if self.default_role.is_none() {
            return Ok(());
        }
        match std::fs::symlink_metadata(self.parent()) {
            Ok(meta)
                if meta.is_dir()
                    && meta.uid() == rustix::process::geteuid().as_raw()
                    && meta.mode() & 0o077 == 0 =>
            {
                Ok(())
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            _ => Err(Error::Storage),
        }
    }

    fn parent(&self) -> &Path {
        self.path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    }

    fn lock_file(&self, suffix: &str) -> Result<File, Error> {
        // Keep the lock inode stable across atomic replacements of the state file.
        self.check_directory()?;
        let mut path = self.path.clone().into_os_string();
        path.push(suffix);
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .map_err(|_| Error::Storage)
    }

    fn try_claim(&self, suffix: &str) -> Result<Option<File>, Error> {
        let file = self.lock_file(suffix)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(_)) => Err(Error::Storage),
        }
    }

    /// Keep publication independent of login and revocation. A daemon and
    /// the CLI can observe a confirmed login at the same time.
    pub fn claim_card(&self) -> Result<Option<File>, Error> {
        self.try_claim(".card.sha256")
    }

    fn writer(&self) -> Result<File, Error> {
        // No await while held. A short invalidation write must not discard
        // an already confirmed QR authorization in a different process.
        let file = self.lock_file(".write.lock")?;
        file.lock().map_err(|_| Error::Storage)?;
        Ok(file)
    }

    fn read(&self) -> Result<Option<Session>, Error> {
        self.check_directory()?;
        let contents = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(Error::Storage),
        };
        let session: Session = serde_json::from_slice(&contents).map_err(|_| Error::Storage)?;
        if session.binding != self.binding {
            return Err(Error::InvalidConfig);
        }
        if session.client_id.is_empty()
            || session.system_id.is_empty()
            || session.machine_guid.is_empty()
            || (!session.token.is_empty()
                && (session.user_id.is_empty()
                    || session.csrf.is_empty()
                    || session.device_id.is_empty()
                    || session.revision.is_empty()))
        {
            return Err(Error::Storage);
        }
        Ok(Some(session))
    }

    fn persist(&self, session: &Session) -> Result<(), Error> {
        let mut tmp = NamedTempFile::new_in(self.parent()).map_err(|_| Error::Storage)?;
        serde_json::to_writer(&mut tmp, session).map_err(|_| Error::Storage)?;
        tmp.flush()
            .and_then(|_| tmp.as_file().sync_all())
            .map_err(|_| Error::Storage)?;
        tmp.persist(&self.path).map_err(|_| Error::Storage)?;
        Ok(())
    }

    pub fn status(&self) -> Result<Status, Error> {
        let state = self
            .read()?
            .as_ref()
            .map_or(State::LoginRequired, Session::state);
        Ok(Status { state })
    }

    pub fn authorized(&self) -> Result<Session, Error> {
        self.read()?
            .filter(|s| s.state() == State::Authorized)
            .ok_or(Error::LoginRequired)
    }

    pub fn expire(&self, stale: &Session) -> Result<(), Error> {
        let _write = self.writer()?;
        if let Some(mut current) = self.read()?
            && !current.expired
            && current.revision == stale.revision
        {
            current.forget_account();
            current.expired = true;
            self.persist(&current)?;
        }
        Ok(())
    }

    /// Forget the account on this installation. Its identifiers and device
    /// registration stay, so a later login does not enroll another device.
    pub fn sign_out(&self) -> Result<(), Error> {
        if self.read()?.is_none() {
            return Ok(());
        }
        let _write = self.writer()?;
        if let Some(mut current) = self.read()? {
            current.forget_account();
            current.expired = false;
            current.revision.clear();
            self.persist(&current)?;
        }
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn prepare(&self) -> Result<(), Error> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(self.parent())
            .map_err(|_| Error::Storage)?;
        self.check_directory()
    }

    pub fn begin(&self) -> Result<Enrollment<'_>, Error> {
        self.prepare()?;
        let claim = self.try_claim(".login.lock")?.ok_or(Error::Busy)?;
        let mut session = match self.read()? {
            Some(session) => session,
            None => {
                let initial = Session::new(&self.binding);
                // Even if device registration is interrupted, the next attempt
                // uses the same installation identifiers.
                self.persist(&initial)?;
                initial
            }
        };
        // Do not leak credentials from the prior account into the QR flow.
        // On cancellation the on-disk account, if any, remains usable.
        session.forget_account();
        Ok(Enrollment {
            store: self,
            _claim: claim,
            session,
        })
    }
}

impl Enrollment<'_> {
    /// Keep a default installation identifiable without disclosing the SSH
    /// operator's login name, machine ID, network interfaces or hostname.
    pub fn default_name(&self) -> String {
        let id = self.session.client_id.chars().take(8).collect::<String>();
        match self.store.default_role {
            Some(role) => format!("wataru-uu-{role}-{id}"),
            None => format!("wataru-uu-{id}"),
        }
    }

    pub fn registered(&mut self, device: String) -> Result<(), Error> {
        self.session.device_id = device;
        self.store.persist(&self.session)
    }

    pub fn confirm(
        mut self,
        user: String,
        token: String,
        csrf: String,
        expires_at: Option<u64>,
    ) -> Result<Status, Error> {
        self.session.user_id = user;
        self.session.token = token;
        self.session.csrf = csrf;
        self.session.expires_at = expires_at;
        self.session.expired = false;
        self.session.revision = Uuid::new_v4().to_string();
        if self.session.state() != State::Authorized {
            return Err(Error::LoginRequired);
        }
        let _write = self.store.writer()?;
        self.store.persist(&self.session)?;
        Ok(Status {
            state: State::Authorized,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn implicit_state_never_falls_back_to_cwd_or_a_shared_folder() {
        let home = Some(PathBuf::from("/example"));
        assert_eq!(
            state_root(Some(".".into()), home.clone()).unwrap(),
            Path::new("/example/.local/state/wataru-uu")
        );
        assert_eq!(
            state_root(Some("/state".into()), home).unwrap(),
            Path::new("/state/wataru-uu")
        );
        assert_eq!(
            state_root(None, Some("relative".into())),
            Err(Error::Storage)
        );
        assert_eq!(state_root(None, None), Err(Error::Storage));
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("implicit");
        assert!(Store::in_user_dir(&root, "../other", "a".into()).is_err());
        let host = Store::in_user_dir(&root, "host", "a".into()).unwrap();
        let client = Store::in_user_dir(&root, "client", "a".into()).unwrap();
        assert_eq!(host.status().unwrap().state, State::LoginRequired);
        assert!(!root.exists());
        let first = host.begin().unwrap().default_name();
        let host_id = first.strip_prefix("wataru-uu-host-").unwrap();
        assert_eq!(host.begin().unwrap().default_name(), first);
        assert!(!client.path.exists());
        let other = client.begin().unwrap().default_name();
        assert_ne!(other.strip_prefix("wataru-uu-client-").unwrap(), host_id);
        assert_eq!(root.metadata().unwrap().mode() & 0o077, 0);
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        assert_eq!(
            Store::in_user_dir(&alias, "host", "a".into())
                .unwrap()
                .status(),
            Err(Error::Storage)
        );
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(host.begin(), Err(Error::Storage)));
        assert_eq!(host.status(), Err(Error::Storage));
    }

    #[test]
    fn registration_survives_abandoned_login_and_concurrent_enrollment_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("account.json"), "first".into());
        assert_eq!(store.status().unwrap().state, State::LoginRequired);
        assert!(!store.path.exists());
        let mut attempt = store.begin().unwrap();
        let client = attempt.session.client_id.clone();
        assert!(matches!(store.begin(), Err(Error::Busy)));
        attempt.registered("device".into()).unwrap();
        drop(attempt);
        let next = store.begin().unwrap();
        assert_eq!(next.session.client_id, client);
        assert_eq!(next.session.device_id, "device");
        assert!(matches!(store.authorized(), Err(Error::LoginRequired)));
        next.confirm("user".into(), "test".into(), "claim".into(), None)
            .unwrap();
        assert_eq!(store.status().unwrap().state, State::Authorized);
        assert_eq!(
            store.path.metadata().unwrap().permissions().mode() & 0o077,
            0
        );
        let other = Store::new(store.path.clone(), "other".into());
        assert!(matches!(other.authorized(), Err(Error::InvalidConfig)));
        assert!(matches!(other.begin(), Err(Error::InvalidConfig)));
    }

    #[test]
    fn late_expiry_cannot_overwrite_new_login_and_failed_relogin_preserves_account() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("id"), "test".into());
        let mut first = store.begin().unwrap();
        first.registered("device".into()).unwrap();
        first
            .confirm("u1".into(), "old".into(), "claim".into(), None)
            .unwrap();
        let stale = store.authorized().unwrap();
        let next = store.begin().unwrap();
        assert!(next.session.token.is_empty());
        assert_eq!(store.authorized().unwrap().user_id, "u1");
        assert_eq!(
            next.confirm("u2".into(), "late".into(), "claim".into(), Some(1)),
            Err(Error::LoginRequired)
        );
        assert_eq!(store.authorized().unwrap().user_id, "u1");
        store
            .begin()
            .unwrap()
            .confirm("u2".into(), "new".into(), "claim".into(), None)
            .unwrap();
        store.expire(&stale).unwrap();
        let current = store.authorized().unwrap();
        assert_eq!(current.user_id, "u2");
        store.expire(&current).unwrap();
        assert_eq!(store.status().unwrap().state, State::Expired);
        assert!(matches!(store.authorized(), Err(Error::LoginRequired)));
        let retry = store.begin().unwrap();
        assert_eq!(retry.session.device_id, "device");
    }

    #[test]
    fn signing_out_revokes_running_sessions_but_keeps_the_registered_device() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("id"), "test".into());
        store.sign_out().unwrap();
        assert!(!store.path.exists());
        let mut login = store.begin().unwrap();
        login.registered("device".into()).unwrap();
        login
            .confirm("u1".into(), "secret".into(), "claim".into(), None)
            .unwrap();
        let running = store.authorized().unwrap();
        store.sign_out().unwrap();
        assert!(matches!(store.authorized(), Err(Error::LoginRequired)));
        assert_eq!(store.status().unwrap().state, State::LoginRequired);
        let saved = std::fs::read_to_string(&store.path).unwrap();
        assert!(!saved.contains("secret") && !saved.contains("claim") && !saved.contains("u1"));
        // A late rejection of the old login cannot mark the new state expired.
        store.expire(&running).unwrap();
        assert_eq!(store.status().unwrap().state, State::LoginRequired);
        let next = store.begin().unwrap().session;
        assert_eq!(next.device_id, "device");
        assert_eq!(next.client_id, running.client_id);
    }

    #[test]
    fn corrupt_state_is_neither_echoed_nor_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("id");
        std::fs::write(&path, "broken-sensitive-test-record").unwrap();
        let store = Store::new(path.clone(), "profile".into());
        assert_eq!(store.status(), Err(Error::Storage));
        assert!(matches!(store.begin(), Err(Error::Storage)));
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "broken-sensitive-test-record"
        );
    }
}
