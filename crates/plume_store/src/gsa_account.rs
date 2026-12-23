use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone)]
pub struct GsaAccount {
    email: String,
    first_name: String,
    adsid: String,
    xcode_gs_token: String,
    #[serde(default)]
    team_id: String,
    /// When this account was first added.
    ///
    /// Accounts stored before this was tracked have none. They all predate every
    /// account that does carry a date, so "unknown" sorts as oldest.
    #[serde(default)]
    added_at: Option<DateTime<Utc>>,
    /// Which device identity this account signed in with.
    ///
    /// `Some(n)` means the anisette state in the profile's `group-n/`
    /// directory; `None` means the machine-wide identity. Several accounts may
    /// share a number (`AccountStore::identities_with_room`).
    /// Fixed at sign-in, because the tokens Apple issued are bound to the
    /// identity that asked for them: signing or refreshing with a different
    /// one gets them rejected.
    #[serde(default)]
    identity_group: Option<u32>,
    /// When this account last signed a device.
    ///
    /// Stamped at signing time, the same moment the device is recorded against
    /// the account, because that is when one of the account's three slots is
    /// spent. Unlike the device entries, which are dropped after seven days,
    /// this is kept for good: it is the only thing that tells an account that
    /// was never used from one whose week simply ran out.
    #[serde(default)]
    last_install_at: Option<DateTime<Utc>>,
    /// Which anisette source this account signed in through: `None` for the
    /// original one (`ani.sidestore.app`, state under `anisette/`), or a named
    /// profile such as `"mac"` or `"windows"` (see `defaults::anisette_config_for` in the
    /// app). Fixed at sign-in for the same reason as `identity_group`: the
    /// tokens only work with the identity that obtained them, so an account
    /// keeps signing through the source it was signed in with.
    #[serde(default)]
    anisette_profile: Option<String>,
    /// Apple refused this account's stored session, so it signs nothing until
    /// it is signed in again.
    ///
    /// Nothing clears this by hand: signing in builds a new record, which
    /// starts without it.
    #[serde(default)]
    sign_in_needed: bool,
    /// The password the account last signed in with, so it can be signed in
    /// again without asking. Plain text, by the owner's choice. `None` for an
    /// account signed in before this was kept.
    #[serde(default)]
    password: Option<String>,
    /// Apple asked for a verification code at the last sign-in, so signing in
    /// again takes a person, password or not.
    #[serde(default)]
    two_factor: bool,
    /// When the account last signed in, by hand or by itself. Unlike
    /// `added_at` it also moves when only the session was renewed.
    #[serde(default)]
    signed_in_at: Option<DateTime<Utc>>,
}

impl std::fmt::Debug for GsaAccount {
    /// Hand written so the password and token can never end up in a log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GsaAccount")
            .field("team_id", &self.team_id)
            .field("identity_group", &self.identity_group)
            .field("sign_in_needed", &self.sign_in_needed)
            .field("two_factor", &self.two_factor)
            .finish_non_exhaustive()
    }
}

impl GsaAccount {
    pub fn new(
        email: String,
        first_name: String,
        adsid: String,
        xcode_gs_token: String,
        team_id: String,
    ) -> Self {
        GsaAccount {
            email,
            first_name,
            adsid,
            xcode_gs_token,
            team_id,
            added_at: Some(Utc::now()),
            identity_group: None,
            last_install_at: None,
            anisette_profile: None,
            sign_in_needed: false,
            password: None,
            two_factor: false,
            signed_in_at: Some(Utc::now()),
        }
    }
    pub fn email(&self) -> &String {
        &self.email
    }
    pub fn first_name(&self) -> &String {
        &self.first_name
    }
    pub fn adsid(&self) -> &String {
        &self.adsid
    }
    pub fn xcode_gs_token(&self) -> &String {
        &self.xcode_gs_token
    }
    pub fn team_id(&self) -> &String {
        &self.team_id
    }
    pub fn set_team_id(&mut self, team_id: String) {
        self.team_id = team_id;
    }
    /// When the account last signed in; for one from before that was kept,
    /// when it was added, which every sign-in moved then.
    pub fn signed_in_at(&self) -> Option<DateTime<Utc>> {
        self.signed_in_at.or(self.added_at)
    }
    pub fn set_signed_in_at(&mut self, signed_in_at: Option<DateTime<Utc>>) {
        self.signed_in_at = signed_in_at;
    }
    pub fn added_at(&self) -> Option<DateTime<Utc>> {
        self.added_at
    }
    pub fn set_added_at(&mut self, added_at: Option<DateTime<Utc>>) {
        self.added_at = added_at;
    }
    pub fn identity_group(&self) -> Option<u32> {
        self.identity_group
    }
    pub fn set_identity_group(&mut self, group: Option<u32>) {
        self.identity_group = group;
    }
    pub fn last_install_at(&self) -> Option<DateTime<Utc>> {
        self.last_install_at
    }
    pub fn set_last_install_at(&mut self, at: Option<DateTime<Utc>>) {
        self.last_install_at = at;
    }
    pub fn anisette_profile(&self) -> Option<&str> {
        self.anisette_profile.as_deref()
    }
    pub fn set_anisette_profile(&mut self, profile: Option<String>) {
        self.anisette_profile = profile;
    }
    pub fn sign_in_needed(&self) -> bool {
        self.sign_in_needed
    }
    pub fn set_sign_in_needed(&mut self, needed: bool) {
        self.sign_in_needed = needed;
    }
    pub fn password(&self) -> Option<&str> {
        self.password.as_deref()
    }
    pub fn set_password(&mut self, password: Option<String>) {
        self.password = password;
    }
    pub fn two_factor(&self) -> bool {
        self.two_factor
    }
    pub fn set_two_factor(&mut self, two_factor: bool) {
        self.two_factor = two_factor;
    }

    /// Takes over the session of `fresh`, the same account signed in again,
    /// and nothing else: unlike a sign-in by hand this does not make the
    /// account count as newly added, and the team chosen for it stays.
    pub fn renew_session(&mut self, fresh: &GsaAccount) {
        self.adsid = fresh.adsid.clone();
        self.xcode_gs_token = fresh.xcode_gs_token.clone();
        self.identity_group = fresh.identity_group;
        self.anisette_profile = fresh.anisette_profile.clone();
        self.password = fresh.password.clone();
        self.two_factor = fresh.two_factor;
        self.signed_in_at = fresh.signed_in_at;
        self.sign_in_needed = false;
        if self.team_id.is_empty() {
            self.team_id = fresh.team_id.clone();
        }
    }
}

pub async fn account_from_session(
    email: String,
    account: plume_core::auth::Account,
) -> Result<GsaAccount, plume_core::Error> {
    let first_name = account.get_name().0;
    let s = plume_core::developer::DeveloperSession::using_account(account).await?;
    let teams_response = s.qh_list_teams().await?;
    let adsid = s.adsid().clone();
    let xcode_gs_token = s.xcode_gs_token().clone();

    let team_id = if teams_response.teams.is_empty() {
        "".to_string()
    } else {
        teams_response.teams[0].team_id.clone()
    };

    Ok(GsaAccount::new(
        email,
        first_name,
        adsid,
        xcode_gs_token,
        team_id,
    ))
}
