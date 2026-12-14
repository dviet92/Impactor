//! Carrying accounts to another computer.
//!
//! An account is more than its entry in `accounts.json`. Its tokens only work
//! with the anisette identity that obtained them (`state.plist`, see
//! [`defaults::anisette_dir`]), and the apps it has signed are only good while
//! the certificate made for its private key (`keys/<team>/key.pem`) lives:
//! without that key the other computer asks Apple for a new certificate, which
//! can revoke the old one. All of it, with the account's device records, goes
//! into one file.
//!
//! That file signs apps as the owner of every account in it, so it is never
//! written in the clear: a password, stretched with scrypt, keys
//! XChaCha20-Poly1305 over the whole payload.

use std::fs;
use std::path::{Path, PathBuf};

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use plume_store::{AccountDevices, AccountStore, GsaAccount};
use rand::RngCore;
use rust_i18n::t;
use serde::{Deserialize, Serialize};

use crate::defaults;

/// Extension of an exported file.
pub const EXTENSION: &str = "impactor";

/// The shortest password an export accepts.
pub const PASSWORD_MIN_CHARS: usize = 8;

const MAGIC: &[u8; 8] = b"PLUMEACC";
const FORMAT: u8 = 1;
/// scrypt cost, as a power of two: 32 MB of memory per guess.
const SCRYPT_LOG_N: u8 = 15;
/// The highest cost accepted from a file, so a damaged one cannot ask for all
/// the memory there is.
const SCRYPT_LOG_N_MAX: u8 = 18;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;
/// Magic, format, scrypt cost, salt, nonce. Everything after is ciphertext.
const HEADER_LEN: usize = MAGIC.len() + 2 + SALT_LEN + NONCE_LEN;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The account's `state.plist` is not on this computer.
    NoIdentity(String),
    NotAnExport,
    /// Made by a build that knows something this one does not.
    Newer,
    /// Wrong password, or the file was altered; the two look the same.
    WrongPassword,
    Io(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::NoIdentity(email) => t!("transfer_no_identity", email = email),
            Self::NotAnExport => t!("transfer_not_an_export"),
            Self::Newer => t!("transfer_newer"),
            Self::WrongPassword => t!("transfer_wrong_password"),
            Self::Io(error) => t!("transfer_io", error = error),
        };
        f.write_str(&message)
    }
}

fn io_at(path: &Path) -> impl Fn(std::io::Error) -> Error + use<> {
    let path = path.display().to_string();
    move |error| Error::Io(format!("{path}: {error}"))
}

/// Accounts on their way between computers, decrypted.
#[derive(Clone, Serialize, Deserialize)]
pub struct Bundle {
    accounts: Vec<BundledAccount>,
    /// The `state.plist` files the accounts use, each once: accounts that
    /// share an identity go on sharing it.
    identities: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct BundledAccount {
    account: GsaAccount,
    /// Index into [`Bundle::identities`].
    identity: usize,
    /// The team's `key.pem`; an account that never signed anything has none.
    key: Option<String>,
    devices: AccountDevices,
}

impl std::fmt::Debug for Bundle {
    /// Hand written so tokens and keys can never end up in a log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bundle")
            .field("accounts", &self.accounts.len())
            .finish_non_exhaustive()
    }
}

/// What an import did with each account of the file.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Imported {
    pub added: Vec<String>,
    /// Already here and working, so left as they were.
    pub skipped: Vec<String>,
}

impl Bundle {
    /// Gathers `emails` and everything they need from the data directory.
    pub fn collect(data: &Path, store: &AccountStore, emails: &[String]) -> Result<Self, Error> {
        let mut bundle = Bundle {
            accounts: Vec::new(),
            identities: Vec::new(),
        };
        // The file each entry of `identities` was read from.
        let mut sources: Vec<PathBuf> = Vec::new();

        for email in emails {
            let Some(account) = store.get_account(email) else {
                continue;
            };

            let path =
                defaults::anisette_dir(data, account.anisette_profile(), account.identity_group())
                    .join("state.plist");
            let identity = match sources.iter().position(|known| *known == path) {
                Some(identity) => identity,
                None => {
                    if !path.exists() {
                        return Err(Error::NoIdentity(email.clone()));
                    }
                    bundle
                        .identities
                        .push(fs::read_to_string(&path).map_err(io_at(&path))?);
                    sources.push(path);
                    sources.len() - 1
                }
            };

            let key = match key_path(data, account.team_id()) {
                Some(path) if path.exists() => {
                    Some(fs::read_to_string(&path).map_err(io_at(&path))?)
                }
                _ => None,
            };

            bundle.accounts.push(BundledAccount {
                account: account.clone(),
                identity,
                key,
                devices: store.devices_of(email),
            });
        }

        Ok(bundle)
    }

    /// Adds the accounts to this computer.
    ///
    /// Identity numbers mean nothing outside the computer that gave them out
    /// -- both have a `group-0`, holding different devices as far as Apple is
    /// concerned -- so every identity gets a number that is free here and the
    /// accounts are pointed at it. The identity itself is unchanged, which is
    /// what their tokens are bound to.
    pub fn install(&self, data: &Path, store: &mut AccountStore) -> Result<Imported, Error> {
        // Nothing is written until the whole file is known to make sense.
        for entry in &self.accounts {
            if !matches!(
                entry.account.anisette_profile(),
                None | Some(defaults::MAC_ANISETTE_PROFILE | defaults::WINDOWS_ANISETTE_PROFILE)
            ) {
                return Err(Error::Newer);
            }
            if entry.identity >= self.identities.len() {
                return Err(Error::NotAnExport);
            }
        }

        let mut imported = Imported::default();
        let mut placed: Vec<Option<u32>> = vec![None; self.identities.len()];

        for entry in &self.accounts {
            let mut account = entry.account.clone();
            let email = account.email().clone();

            if !store.can_import(&email) {
                imported.skipped.push(email);
                continue;
            }

            let group = match placed[entry.identity] {
                Some(group) => group,
                None => {
                    let profile = account.anisette_profile();
                    let group = defaults::unused_identity_in(
                        data,
                        profile,
                        store.identity_for_new_sign_in(),
                    );
                    write(
                        &defaults::anisette_dir(data, profile, Some(group)).join("state.plist"),
                        &self.identities[entry.identity],
                    )?;
                    placed[entry.identity] = Some(group);
                    group
                }
            };
            account.set_identity_group(Some(group));

            if let (Some(key), Some(path)) = (&entry.key, key_path(data, account.team_id())) {
                place_key(&path, key, team_in_use(store, &account))?;
            }

            store
                .import_account_sync(account, entry.devices.clone())
                .map_err(|error| Error::Io(error.to_string()))?;
            imported.added.push(email);
        }

        Ok(imported)
    }

    /// Encrypts the bundle under `password`.
    pub fn seal(&self, password: &str) -> Result<Vec<u8>, Error> {
        self.seal_with_cost(password, SCRYPT_LOG_N)
    }

    fn seal_with_cost(&self, password: &str, log_n: u8) -> Result<Vec<u8>, Error> {
        let payload = serde_json::to_vec(self).map_err(|error| Error::Io(error.to_string()))?;

        let mut random = [0u8; SALT_LEN + NONCE_LEN];
        rand::rngs::OsRng.fill_bytes(&mut random);

        let mut file = Vec::with_capacity(HEADER_LEN + payload.len() + 16);
        file.extend_from_slice(MAGIC);
        file.extend_from_slice(&[FORMAT, log_n]);
        file.extend_from_slice(&random);

        let (salt, nonce) = random.split_at(SALT_LEN);
        let sealed = cipher(password, salt, log_n)?
            .encrypt(
                XNonce::from_slice(nonce),
                Payload {
                    msg: &payload,
                    aad: &file,
                },
            )
            .map_err(|error| Error::Io(error.to_string()))?;
        file.extend_from_slice(&sealed);
        Ok(file)
    }

    /// Decrypts what [`seal`](Self::seal) produced.
    pub fn open(file: &[u8], password: &str) -> Result<Self, Error> {
        if file.len() < HEADER_LEN || !file.starts_with(MAGIC) {
            return Err(Error::NotAnExport);
        }
        let (header, sealed) = file.split_at(HEADER_LEN);
        let (format, log_n) = (header[MAGIC.len()], header[MAGIC.len() + 1]);
        if format > FORMAT {
            return Err(Error::Newer);
        }
        if log_n == 0 || log_n > SCRYPT_LOG_N_MAX {
            return Err(Error::NotAnExport);
        }
        let (salt, nonce) = header[MAGIC.len() + 2..].split_at(SALT_LEN);

        let payload = cipher(password, salt, log_n)?
            .decrypt(
                XNonce::from_slice(nonce),
                Payload {
                    msg: sealed,
                    aad: header,
                },
            )
            .map_err(|_| Error::WrongPassword)?;

        serde_json::from_slice(&payload).map_err(|_| Error::NotAnExport)
    }
}

fn cipher(password: &str, salt: &[u8], log_n: u8) -> Result<XChaCha20Poly1305, Error> {
    let params =
        scrypt::Params::new(log_n, 8, 1, 32).map_err(|error| Error::Io(error.to_string()))?;
    let mut key = [0u8; 32];
    scrypt::scrypt(password.as_bytes(), salt, &params, &mut key)
        .map_err(|error| Error::Io(error.to_string()))?;
    Ok(XChaCha20Poly1305::new(&key.into()))
}

/// Where a team's private key is kept. `None` for a team id that is empty or
/// is not one: it becomes a directory name, and an imported file is not to
/// choose directories.
fn key_path(data: &Path, team_id: &str) -> Option<PathBuf> {
    (!team_id.is_empty() && team_id.chars().all(|c| c.is_ascii_alphanumeric()))
        .then(|| data.join("keys").join(team_id).join("key.pem"))
}

/// Whether an account here other than `account` signs with the same team, and
/// so with the same key file.
fn team_in_use(store: &AccountStore, account: &GsaAccount) -> bool {
    store.accounts().values().any(|other| {
        other.team_id() == account.team_id() && !other.email().eq_ignore_ascii_case(account.email())
    })
}

/// Writes an imported key. One already here is kept if another account needs
/// it, and set aside rather than lost if not.
fn place_key(path: &Path, key: &str, in_use: bool) -> Result<(), Error> {
    if path.exists() {
        if in_use || fs::read_to_string(path).is_ok_and(|here| here == key) {
            return Ok(());
        }
        fs::rename(path, path.with_extension("pem.bak")).map_err(io_at(path))?;
    }
    write(path, key)
}

fn write(path: &Path, contents: &str) -> Result<(), Error> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io_at(parent))?;
    }
    fs::write(path, contents).map_err(io_at(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A data directory of its own, removed when the test is done.
    struct Computer(PathBuf);

    impl Computer {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("plume_transfer_{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn identity(&self, profile: Option<&str>, group: Option<u32>, contents: &str) {
            let dir = defaults::anisette_dir(&self.0, profile, group);
            write(&dir.join("state.plist"), contents).unwrap();
        }

        /// The identity `email` signs with here.
        fn identity_of(&self, store: &AccountStore, email: &str) -> String {
            let account = store.get_account(email).unwrap();
            let dir = defaults::anisette_dir(
                &self.0,
                account.anisette_profile(),
                account.identity_group(),
            );
            fs::read_to_string(dir.join("state.plist")).unwrap()
        }

        fn key(&self, team: &str) -> Option<String> {
            fs::read_to_string(key_path(&self.0, team).unwrap()).ok()
        }
    }

    impl Drop for Computer {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn add(
        store: &mut AccountStore,
        email: &str,
        team: &str,
        profile: Option<&str>,
        group: Option<u32>,
    ) {
        let mut account = GsaAccount::new(
            email.to_string(),
            "Test".to_string(),
            "adsid".to_string(),
            format!("token of {email}"),
            team.to_string(),
        );
        account.set_anisette_profile(profile.map(str::to_string));
        account.set_identity_group(group);
        store.accounts_add_sync(account).unwrap();
    }

    fn emails(list: &[&str]) -> Vec<String> {
        list.iter().map(|email| email.to_string()).collect()
    }

    #[test]
    fn accounts_arrive_with_their_own_identities_and_keys() {
        let (old, new) = (Computer::new(), Computer::new());

        // Every layout there is: numbered, shared "machine", and the original
        // identity in the data directory itself.
        let mut from = AccountStore::default();
        old.identity(Some("mac"), Some(0), "old mac 0");
        old.identity(Some("mac"), None, "old mac machine");
        old.identity(None, None, "old original");
        add(&mut from, "numbered@x.com", "TEAM1", Some("mac"), Some(0));
        add(&mut from, "shared1@x.com", "TEAM2", Some("mac"), None);
        add(&mut from, "shared2@x.com", "TEAM3", Some("mac"), None);
        add(&mut from, "original@x.com", "TEAM4", None, None);
        add(&mut from, "stays@x.com", "TEAM5", Some("mac"), Some(0));
        write(&key_path(&old.0, "TEAM1").unwrap(), "key 1").unwrap();

        // The other computer has accounts of its own under the same numbers.
        let mut to = AccountStore::default();
        new.identity(Some("mac"), Some(0), "new mac 0");
        new.identity(None, None, "new original");
        add(&mut to, "local@x.com", "TEAM9", Some("mac"), Some(0));
        add(&mut to, "local-old@x.com", "TEAM8", None, None);

        let wanted = emails(&[
            "numbered@x.com",
            "shared1@x.com",
            "shared2@x.com",
            "original@x.com",
        ]);
        let file = Bundle::collect(&old.0, &from, &wanted)
            .unwrap()
            .seal_with_cost("password", 4)
            .unwrap();
        let imported = Bundle::open(&file, "password")
            .unwrap()
            .install(&new.0, &mut to)
            .unwrap();

        assert_eq!(imported.added, wanted);
        assert!(to.get_account("stays@x.com").is_none());

        assert_eq!(new.identity_of(&to, "numbered@x.com"), "old mac 0");
        assert_eq!(new.identity_of(&to, "shared1@x.com"), "old mac machine");
        assert_eq!(new.identity_of(&to, "original@x.com"), "old original");
        assert_eq!(new.identity_of(&to, "local@x.com"), "new mac 0");
        assert_eq!(new.identity_of(&to, "local-old@x.com"), "new original");

        // Sharing is kept, and no two different identities meet on a number.
        let group = |email: &str| to.get_account(email).unwrap().identity_group();
        assert_eq!(group("shared1@x.com"), group("shared2@x.com"));
        assert_ne!(group("shared1@x.com"), group("numbered@x.com"));

        assert_eq!(
            to.get_account("numbered@x.com").unwrap().xcode_gs_token(),
            "token of numbered@x.com"
        );
        assert_eq!(new.key("TEAM1").as_deref(), Some("key 1"));
        assert_eq!(new.key("TEAM2"), None);
    }

    #[test]
    fn a_working_account_is_left_alone_and_an_old_key_is_set_aside() {
        let (old, new) = (Computer::new(), Computer::new());
        let mut from = AccountStore::default();
        old.identity(Some("mac"), Some(0), "old");
        add(&mut from, "a@x.com", "TEAM1", Some("mac"), Some(0));
        add(&mut from, "b@x.com", "TEAM2", Some("mac"), Some(0));
        write(&key_path(&old.0, "TEAM1").unwrap(), "old key a").unwrap();
        write(&key_path(&old.0, "TEAM2").unwrap(), "old key b").unwrap();

        let mut to = AccountStore::default();
        new.identity(Some("mac"), Some(0), "new");
        add(&mut to, "A@X.com", "TEAM1", Some("mac"), Some(0));
        write(&key_path(&new.0, "TEAM1").unwrap(), "new key a").unwrap();
        write(&key_path(&new.0, "TEAM2").unwrap(), "left over").unwrap();

        let bundle = Bundle::collect(&old.0, &from, &emails(&["a@x.com", "b@x.com"])).unwrap();
        let imported = bundle.install(&new.0, &mut to).unwrap();

        assert_eq!(imported.skipped, ["a@x.com"]);
        assert_eq!(imported.added, ["b@x.com"]);
        assert_eq!(new.identity_of(&to, "A@X.com"), "new");
        assert_eq!(new.key("TEAM1").as_deref(), Some("new key a"));
        assert_eq!(new.key("TEAM2").as_deref(), Some("old key b"));
        assert_eq!(
            fs::read_to_string(new.0.join("keys/TEAM2/key.pem.bak")).unwrap(),
            "left over"
        );
    }

    #[test]
    fn only_the_right_password_opens_an_untouched_file() {
        let old = Computer::new();
        let mut from = AccountStore::default();
        old.identity(Some("mac"), Some(0), "secret identity");
        add(&mut from, "a@x.com", "TEAM1", Some("mac"), Some(0));
        let bundle = Bundle::collect(&old.0, &from, &emails(&["a@x.com"])).unwrap();
        let file = bundle.seal_with_cost("password", 4).unwrap();

        let readable = String::from_utf8_lossy(&file);
        assert!(!readable.contains("a@x.com") && !readable.contains("secret"));
        assert!(!format!("{bundle:?}").contains("token"));

        let opened = Bundle::open(&file, "password").unwrap();
        assert_eq!(opened.accounts[0].account.email(), "a@x.com");
        let refusal = |file: &[u8], password: &str| Bundle::open(file, password).unwrap_err();
        assert_eq!(refusal(&file, "Password"), Error::WrongPassword);

        let mut altered = file.clone();
        *altered.last_mut().unwrap() ^= 1;
        assert_eq!(refusal(&altered, "password"), Error::WrongPassword);

        assert_eq!(refusal(b"PK\x03\x04", "password"), Error::NotAnExport);
        let mut newer = file;
        newer[MAGIC.len()] = FORMAT + 1;
        assert_eq!(refusal(&newer, "password"), Error::Newer);
    }

    #[test]
    fn an_account_without_its_identity_is_not_exported() {
        let old = Computer::new();
        let mut from = AccountStore::default();
        add(&mut from, "a@x.com", "TEAM1", Some("mac"), Some(7));

        assert_eq!(
            Bundle::collect(&old.0, &from, &emails(&["a@x.com"])).unwrap_err(),
            Error::NoIdentity("a@x.com".to_string())
        );
    }

    #[test]
    fn a_team_id_never_becomes_a_path() {
        let data = Path::new("data");
        assert!(key_path(data, "ABCDE12345").is_some());
        for team in ["", "..", "../../x", "a/b", "a\\b", "C:"] {
            assert!(key_path(data, team).is_none(), "{team}");
        }
    }

    #[test]
    fn the_real_cost_round_trips() {
        let bundle = Bundle {
            accounts: Vec::new(),
            identities: Vec::new(),
        };
        let started = std::time::Instant::now();
        let file = bundle.seal("password").unwrap();
        println!("sealed in {:?}", started.elapsed());
        assert!(Bundle::open(&file, "password").is_ok());
    }
}
