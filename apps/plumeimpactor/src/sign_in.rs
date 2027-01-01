//! Signing Apple IDs in, and signing one in again when Apple drops its session.
//!
//! Everything that works with a stored account opens it with [`open_session`].
//! When Apple says the session has expired and the account's password is saved,
//! that signs it in again by itself and carries on. An account Apple asks a
//! verification code for is left to the user.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use plume_core::Error;
use plume_core::auth::{Account, TwoFactorAction, TwoFactorRequest};
use plume_core::developer::{DeveloperSession, qh::teams::TeamsResponse};
use plume_store::{AccountStore, GsaAccount};

use crate::defaults;

/// How the error of [`open_session`] begins when the session has expired but
/// signing in again may still work later: the account is fine as far as anyone
/// knows, so it is not to be marked.
pub const NOT_NOW: &str = "Could not sign in again for now";

/// No sign-in is tried by itself for this long after one Apple or the network
/// turned away. The refresh daemon comes round every few minutes, and asking
/// each time is what turns a rate limit into a block.
const PAUSE: Duration = Duration::from_secs(10 * 60);

/// Apple's "possible environment mismatch": it does not know the machine the
/// request came from. Many identities fresh from the Mac anisette server are
/// like that: 9 of 27 on the morning of 23 December 2026, 9 of 13 later that
/// day. Such an identity is still refused minutes later, while another one may
/// work at once. Answered before the password is looked at, so it says nothing
/// about the account.
const UNKNOWN_MACHINE: i64 = -29004;

/// How many identities one sign-in goes through before giving up, shared ones
/// included.
const IDENTITY_ATTEMPTS: usize = 10;

/// Set when an account was changed on disk behind the window's back.
static STORE_CHANGED: AtomicBool = AtomicBool::new(false);

/// Whether the account list on disk has changed since the last call.
pub fn take_store_changed() -> bool {
    STORE_CHANGED.swap(false, Ordering::AcqRel)
}

/// Recognises a stored Apple session that Apple no longer accepts.
///
/// The tokens kept for an account do expire, and once they do every call fails
/// with developer API error 1100 until the account is signed in again.
pub fn is_session_expired_error(message: &str) -> bool {
    let message = message.to_ascii_lowercase();

    message.contains("session has expired")
        || message.contains("please log in")
        || message.contains("error 1100")
}

/// `ab…@domain` -- enough to tell accounts apart in a log, not enough to
/// identify one.
pub fn redact_email(email: &str) -> String {
    match email.split_once('@') {
        Some((local, domain)) => {
            let keep: String = local.chars().take(2).collect();
            format!("{keep}…@{domain}")
        }
        None => {
            let keep: String = email.chars().take(2).collect();
            format!("{keep}…")
        }
    }
}

fn store_path() -> PathBuf {
    defaults::get_data_path().join("accounts.json")
}

/// The device identity `email` signs in under through `profile`: one other
/// accounts use, if the settings let it join them and Apple can be expected to
/// take it, or else a new one, held by no stored account and not yet on disk. A
/// store that cannot be read leaves only that last check.
///
/// `refused` are the ones turned away during this sign-in, in case marking
/// them on disk failed.
fn identity_for_sign_in(profile: &str, email: &str, refused: &[u32]) -> u32 {
    match AccountStore::load_sync(&Some(store_path())) {
        Ok(store) => pick_identity(&store, &defaults::get_data_path(), profile, email, refused),
        Err(err) => {
            log::warn!(
                "[login] could not read account store ({err}); picking an identity from disk alone"
            );
            defaults::unused_identity(profile, 0)
        }
    }
}

fn pick_identity(
    store: &AccountStore,
    data: &Path,
    profile: &str,
    email: &str,
    refused: &[u32],
) -> u32 {
    store
        .identities_with_room(profile, email, chrono::Utc::now())
        .into_iter()
        .find(|identity| {
            let dir = defaults::anisette_dir(data, Some(profile), Some(*identity));
            // One whose files are gone would be created anew under the old
            // number, as a device its other accounts never signed in on.
            !refused.contains(identity)
                && !defaults::is_identity_refused(&dir)
                && defaults::identity_has_current_serial(&dir)
        })
        .unwrap_or_else(|| {
            defaults::unused_identity_in(data, Some(profile), store.identity_for_new_sign_in())
        })
}

/// Signs an Apple ID in and returns its account, ready to be stored.
///
/// Every sign-in, new or repeated, goes through the current sign-in anisette
/// profile, under a device identity of its own or one shared as the settings
/// allow. Both are decided before the request and written onto the account after: Apple binds the tokens to the
/// fingerprint that asked, so signing later with a different one gets them
/// rejected.
pub async fn sign_in(
    email: String,
    password: String,
    two_factor: impl Fn(TwoFactorRequest) -> Result<TwoFactorAction, String>,
) -> Result<GsaAccount, Error> {
    let profile = defaults::SIGN_IN_ANISETTE_PROFILE;
    let asked_for_code = Cell::new(false);
    let mut tried = Vec::new();
    let (identity, session) = with_known_machine(async || {
        // Coming back here means Apple refused the ones tried so far.
        let identity = identity_for_sign_in(profile, &email, &tried);
        tried.push(identity);
        log::info!(
            "[login] identity for {}: {profile} group {identity}",
            redact_email(&email)
        );
        let session = Account::login(
            || Ok((email.clone(), password.clone())),
            |request| {
                asked_for_code.set(true);
                two_factor(request)
            },
            defaults::anisette_config_for(Some(profile), Some(identity)),
        )
        .await;
        if matches!(session, Err(Error::AuthSrpWithMessage(UNKNOWN_MACHINE, _))) {
            let dir = defaults::anisette_dir(
                &defaults::get_data_path(),
                Some(profile),
                Some(identity),
            );
            if let Err(err) = defaults::mark_identity_refused(&dir) {
                log::warn!("[login] could not mark identity {identity} as refused: {err}");
            }
        }
        Ok((identity, session?))
    })
    .await?;

    let mut account = plume_store::account_from_session(email, session).await?;
    account.set_identity_group(Some(identity));
    account.set_anisette_profile(Some(profile.to_string()));
    account.set_password(Some(password));
    account.set_two_factor(asked_for_code.get());
    Ok(account)
}

/// Runs `attempt`, a sign-in under another identity each time, until Apple knows
/// the machine. Any other answer is final.
async fn with_known_machine<T>(
    mut attempt: impl AsyncFnMut() -> Result<T, Error>,
) -> Result<T, Error> {
    for tried in 1..=IDENTITY_ATTEMPTS {
        match attempt().await {
            Err(Error::AuthSrpWithMessage(UNKNOWN_MACHINE, _)) => log::warn!(
                "[login] Apple does not know this identity ({tried} of {IDENTITY_ATTEMPTS})"
            ),
            other => return other,
        }
    }
    Err(Error::AuthSrpWithMessage(
        -1,
        format!(
            "Apple refused {IDENTITY_ATTEMPTS} device identities in a row. This is not a \
             wrong password. Try again in a few minutes."
        ),
    ))
}

/// An account's developer session, known to work.
pub struct Opened {
    pub session: DeveloperSession,
    pub teams: TeamsResponse,
    /// The account as it is now, when it had to be signed in again. Already
    /// saved; a caller holding a store of its own puts it there too.
    pub renewed: Option<GsaAccount>,
}

async fn connect(account: &GsaAccount) -> Result<(DeveloperSession, TeamsResponse), String> {
    let session = DeveloperSession::new(
        account.adsid().clone(),
        account.xcode_gs_token().clone(),
        defaults::anisette_config(account),
    )
    .await
    .map_err(|e| e.to_string())?;
    let teams = session.qh_list_teams().await.map_err(|e| e.to_string())?;
    Ok((session, teams))
}

/// Opens `account`'s session, signing it in again first if Apple has dropped
/// it. `notify` is told what is happening when that takes a while.
///
/// An error for which [`is_session_expired_error`] holds means only the user
/// can sign the account in; one starting with [`NOT_NOW`] that it may work
/// later.
pub async fn open_session(
    account: &GsaAccount,
    notify: impl Fn(String),
) -> Result<Opened, String> {
    static SIGN_INS: tokio::sync::Mutex<SignIns> = tokio::sync::Mutex::const_new(SignIns::new());

    let expired = match connect(account).await {
        Ok((session, teams)) => {
            return Ok(Opened {
                session,
                teams,
                renewed: None,
            });
        }
        Err(e) if is_session_expired_error(&e) => e,
        Err(e) => return Err(e),
    };

    // One at a time, whichever lane or daemon asks.
    let renewed = SIGN_INS
        .lock()
        .await
        .renew(&store_path(), account, &notify, sign_in_unattended)
        .await
        .map_err(|failure| match failure {
            Failure::NeedsUser(None) => expired,
            Failure::NeedsUser(Some(reason)) => {
                format!("Your session has expired and signing in again failed: {reason}")
            }
            Failure::NotNow(reason) => format!("{NOT_NOW}: {reason}"),
        })?;

    let (session, teams) = connect(&renewed).await?;
    Ok(Opened {
        session,
        teams,
        renewed: Some(renewed),
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Failure {
    /// Trying again by itself will not help. The reason, when a sign-in was
    /// actually tried.
    NeedsUser(Option<String>),
    /// Nothing wrong with the account as far as anyone knows.
    NotNow(String),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        match error {
            // -1 is what the sign-in reports once its own retries of a busy
            // Apple, a rate limit, a dropped connection or an identity Apple
            // does not know are used up.
            Error::AuthSrpWithMessage(-1, reason) => Self::NotNow(reason),
            Error::Reqwest(_)
            | Error::AppleBusy(_)
            | Error::RateLimited { .. }
            | Error::Anisette(_) => Self::NotNow(error.to_string()),
            // Everything else counts against the account, known or not: a
            // wrong password tried over and over gets an Apple ID locked.
            _ => Self::NeedsUser(Some(error.to_string())),
        }
    }
}

/// A sign-in with nobody there to enter a code. On a thread of its own, so a
/// panic in it is a failed sign-in and not the end of the refresh daemon.
async fn sign_in_unattended(email: String, password: String) -> Result<GsaAccount, Failure> {
    tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| Failure::NotNow(e.to_string()))?;
        let asked_for_code = Cell::new(false);
        let result = runtime.block_on(sign_in(email, password, |_| {
            asked_for_code.set(true);
            Err("nobody to enter it".to_string())
        }));
        if asked_for_code.get() {
            return Err(Failure::NeedsUser(Some(
                "Apple asks for a verification code".to_string(),
            )));
        }
        result.map_err(Failure::from)
    })
    .await
    .unwrap_or_else(|e| Err(Failure::NeedsUser(Some(format!("the sign-in stopped: {e}")))))
}

/// The sign-ins done without the user, spaced out the way adding from a list
/// spaces them.
struct SignIns {
    last: Option<Instant>,
    paused_until: Option<Instant>,
}

impl SignIns {
    const fn new() -> Self {
        Self {
            last: None,
            paused_until: None,
        }
    }

    /// Signs `account` in again and saves the result to the store at `path`.
    /// When only the user can, the account is marked there instead, which also
    /// keeps this from being tried a second time.
    async fn renew<F>(
        &mut self,
        path: &Path,
        account: &GsaAccount,
        notify: &impl Fn(String),
        sign_in: impl FnOnce(String, String) -> F,
    ) -> Result<GsaAccount, Failure>
    where
        F: Future<Output = Result<GsaAccount, Failure>>,
    {
        let email = account.email();
        let load = || {
            AccountStore::load_sync(&Some(path.to_path_buf()))
                .map_err(|e| Failure::NotNow(format!("could not read the account list: {e}")))
        };

        let store = load()?;
        let Some(stored) = store.get_account(email) else {
            return Err(Failure::NeedsUser(None));
        };
        // Someone else got here first while this was waiting for its turn.
        if stored.xcode_gs_token() != account.xcode_gs_token() && !stored.sign_in_needed() {
            return Ok(stored.clone());
        }
        let password = stored
            .password()
            .filter(|_| !stored.sign_in_needed() && !stored.two_factor());
        let Some(password) = password.map(str::to_string) else {
            mark(path, email);
            return Err(Failure::NeedsUser(None));
        };

        if self.paused_until.is_some_and(|until| Instant::now() < until) {
            return Err(Failure::NotNow(
                "an earlier sign-in was turned away, waiting a few minutes".to_string(),
            ));
        }

        let gap = Duration::from_secs(store.network().bulk_gap_secs);
        let wait = self
            .last
            .map_or(Duration::ZERO, |last| gap.saturating_sub(last.elapsed()));
        if !wait.is_zero() {
            notify(format!(
                "Waiting {}s before signing in {email} again...",
                wait.as_secs() + 1
            ));
            tokio::time::sleep(wait).await;
        }

        log::info!("[login] session of {} expired; signing in again", redact_email(email));
        notify(format!("Session expired, signing in {email} again..."));
        let result = sign_in(email.clone(), password).await;
        self.last = Some(Instant::now());

        match result {
            Ok(fresh) => {
                let mut renewed = account.clone();
                renewed.renew_session(&fresh);
                // Read again: the sign-in took a while.
                match load().map(|mut store| store.renew_session_sync(&fresh)) {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => log::warn!("Failed to save the new session: {e}"),
                    Err(failure) => log::warn!("Failed to save the new session: {failure:?}"),
                }
                STORE_CHANGED.store(true, Ordering::Release);
                Ok(renewed)
            }
            Err(failure) => {
                log::warn!(
                    "[login] could not sign {} in again: {failure:?}",
                    redact_email(email)
                );
                match failure {
                    Failure::NeedsUser(_) => mark(path, email),
                    Failure::NotNow(_) => self.paused_until = Some(Instant::now() + PAUSE),
                }
                Err(failure)
            }
        }
    }
}

/// Marks `email` as needing the user, unless it already is.
fn mark(path: &Path, email: &str) {
    let marked = AccountStore::load_sync(&Some(path.to_path_buf())).and_then(|mut store| {
        match store.get_account(email) {
            Some(account) if !account.sign_in_needed() => store.mark_sign_in_needed_sync(email),
            _ => Ok(()),
        }
    });
    match marked {
        Ok(()) => STORE_CHANGED.store(true, Ordering::Release),
        Err(e) => log::warn!("Failed to save that an account needs signing in again: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMAIL: &str = "a@x.com";

    fn account(token: &str) -> GsaAccount {
        GsaAccount::new(
            EMAIL.to_string(),
            "Test".to_string(),
            "adsid".to_string(),
            token.to_string(),
            "TEAM".to_string(),
        )
    }

    /// An accounts.json of its own, removed when the test is done.
    struct Saved(PathBuf);

    impl Saved {
        fn new(password: Option<&str>, two_factor: bool) -> Self {
            let saved = Self(
                std::env::temp_dir().join(format!("plume_sign_in_{}.json", uuid::Uuid::new_v4())),
            );
            let mut stored = account("old");
            stored.set_password(password.map(str::to_string));
            stored.set_two_factor(two_factor);
            saved.store().accounts_add_sync(stored).unwrap();
            saved
        }

        fn store(&self) -> AccountStore {
            AccountStore::load_sync(&Some(self.0.clone())).unwrap()
        }

        fn account(&self) -> GsaAccount {
            self.store().get_account(EMAIL).unwrap().clone()
        }

        /// Renews the account whose token was `old`; `apple` is what a sign-in
        /// comes back with. Also says whether one was tried.
        async fn renew(
            &self,
            sign_ins: &mut SignIns,
            apple: Result<(), Failure>,
        ) -> (Result<GsaAccount, Failure>, bool) {
            let tried = Cell::new(false);
            let result = sign_ins
                .renew(&self.0, &account("old"), &|_| {}, |_, password| {
                    tried.set(true);
                    async move {
                        apple?;
                        let mut fresh = account("new");
                        fresh.set_password(Some(password));
                        Ok(fresh)
                    }
                })
                .await;
            (result, tried.get())
        }
    }

    impl Drop for Saved {
        fn drop(&mut self) {
            std::fs::remove_file(&self.0).ok();
        }
    }

    #[tokio::test]
    async fn a_saved_password_brings_the_session_back_once_for_everyone() {
        let saved = Saved::new(Some("secret"), false);
        let mut sign_ins = SignIns::new();

        let (renewed, tried) = saved.renew(&mut sign_ins, Ok(())).await;
        assert!(tried);
        assert_eq!(renewed.unwrap().xcode_gs_token(), "new");
        assert_eq!(saved.account().xcode_gs_token(), "new");
        assert_eq!(saved.account().password(), Some("secret"));

        // Still holding the old token, another caller gets the new one.
        let (renewed, tried) = saved.renew(&mut sign_ins, Ok(())).await;
        assert!(!tried);
        assert_eq!(renewed.unwrap().xcode_gs_token(), "new");
    }

    #[tokio::test]
    async fn an_account_that_takes_the_user_is_marked_without_trying() {
        for saved in [Saved::new(None, false), Saved::new(Some("secret"), true)] {
            let (result, tried) = saved.renew(&mut SignIns::new(), Ok(())).await;
            assert_eq!(result.unwrap_err(), Failure::NeedsUser(None));
            assert!(!tried);
            assert!(saved.account().sign_in_needed());
        }
    }

    #[tokio::test]
    async fn a_refused_password_is_tried_once() {
        let saved = Saved::new(Some("changed since"), false);
        let mut sign_ins = SignIns::new();
        let wrong = || {
            Failure::from(Error::AuthSrpWithMessage(
                -22406,
                "Enter the correct password for this Apple Account.".to_string(),
            ))
        };

        let (result, tried) = saved.renew(&mut sign_ins, Err(wrong())).await;
        assert!(tried && matches!(result, Err(Failure::NeedsUser(Some(_)))));
        assert!(saved.account().sign_in_needed());

        let (_, tried) = saved.renew(&mut sign_ins, Ok(())).await;
        assert!(!tried);
    }

    #[test]
    fn a_shared_identity_is_used_until_apple_refuses_it() {
        let data = std::env::temp_dir().join(format!("plume_identities_{}", uuid::Uuid::new_v4()));
        let on_disk = |identity: u32, serial: Option<&str>| {
            let dir = defaults::anisette_dir(&data, Some("mac"), Some(identity));
            std::fs::create_dir_all(&dir).unwrap();
            let mut state = plist::Dictionary::new();
            if let Some(serial) = serial {
                state.insert("serial".to_string(), serial.into());
            }
            plist::to_file_xml(dir.join("state.plist"), &state).unwrap();
        };
        let saved = Saved::new(None, false);
        let mut store = saved.store();
        let mut network = store.network().clone();
        network.accounts_per_identity = 3;
        store.set_network_sync(network).unwrap();
        // Four identities in use: one without its files, one from before they
        // had a serial number, one with a number Apple has blocked, and one
        // Apple takes.
        for (email, identity) in [
            ("a@x.com", 0),
            ("b@x.com", 1),
            ("c@x.com", 2),
            ("d@x.com", 3),
        ] {
            let mut account = GsaAccount::new(
                email.to_string(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            );
            account.set_anisette_profile(Some("mac".to_string()));
            account.set_identity_group(Some(identity));
            store.accounts_add_sync(account).unwrap();
        }
        on_disk(1, None);
        on_disk(2, Some("C02000000000"));
        on_disk(3, Some(plume_core::ANISETTE_SERIAL));
        on_disk(4, Some(plume_core::ANISETTE_SERIAL));

        let pick = |refused: &[u32]| pick_identity(&store, &data, "mac", "new@x.com", refused);
        assert_eq!(pick(&[]), 3);
        // 4 is on disk but nobody's: a sign-in that failed left it.
        assert_eq!(pick(&[3]), 5);

        // The next sign-in, or the program started again, still knows.
        let dir = defaults::anisette_dir(&data, Some("mac"), Some(3));
        defaults::mark_identity_refused(&dir).unwrap();
        assert_eq!(pick(&[]), 5);

        std::fs::remove_dir_all(&data).ok();
    }

    #[tokio::test]
    async fn an_identity_apple_does_not_know_is_swapped_for_another() {
        let refuse = |code| Err::<(), _>(Error::AuthSrpWithMessage(code, "no".to_string()));
        let run = async |answers: &[i64]| {
            let mut tried = 0;
            let result = with_known_machine(async || {
                tried += 1;
                match answers.get(tried - 1).copied().unwrap_or(UNKNOWN_MACHINE) {
                    0 => Ok(()),
                    code => refuse(code),
                }
            })
            .await;
            (result, tried)
        };

        let (result, tried) = run(&[UNKNOWN_MACHINE, UNKNOWN_MACHINE, 0]).await;
        assert!(result.is_ok() && tried == 3);

        // A wrong password is not worth a second identity.
        let (result, tried) = run(&[-22406]).await;
        assert!(result.is_err() && tried == 1);

        // Never the account's fault, so it must not end up marked.
        let (result, tried) = run(&[]).await;
        assert_eq!(tried, IDENTITY_ATTEMPTS);
        assert!(matches!(Failure::from(result.unwrap_err()), Failure::NotNow(_)));
    }

    #[tokio::test]
    async fn a_rate_limit_pauses_sign_ins_and_marks_nobody() {
        let saved = Saved::new(Some("secret"), false);
        let mut sign_ins = SignIns::new();
        let limited = Failure::from(Error::AuthSrpWithMessage(-1, "HTTP 429".to_string()));

        let (result, tried) = saved.renew(&mut sign_ins, Err(limited)).await;
        assert!(tried && matches!(result, Err(Failure::NotNow(_))));
        assert!(!saved.account().sign_in_needed());

        let (result, tried) = saved.renew(&mut sign_ins, Ok(())).await;
        assert!(!tried && matches!(result, Err(Failure::NotNow(_))));

        sign_ins.paused_until = Some(Instant::now());
        sign_ins.last = None;
        assert!(saved.renew(&mut sign_ins, Ok(())).await.0.is_ok());
    }
}
