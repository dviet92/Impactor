use std::time::Duration;

use omnisette::AnisetteConfiguration;
use plist::{Dictionary, Value};
use reqwest::header::{HeaderMap, HeaderValue};
use sha2::{Digest, Sha256};
use srp::groups::G2048;

use crate::Error;

use crate::auth::account::{check_error, parse_response};
use crate::auth::anisette_data::AnisetteData;
use crate::auth::{
    Account, ChallengeRequest, ChallengeRequestBody, GSA_ENDPOINT, GSA_USER_AGENT, InitRequest,
    InitRequestBody,
    LoginState, RequestHeader, TrustedPhoneNumber, TwoFactorAction, TwoFactorMethod,
    TwoFactorRequest,
};

#[macro_export]
macro_rules! plist_get_string {
    ($base:expr, $( $path:literal )+, $final_key:literal) => {{
        let mut current_val = $base;
        $(
            current_val = current_val
                .get($path)
                .expect(concat!("Missing dictionary key: ", $path))
                .as_dictionary()
                .expect(concat!("Key value is not a dictionary: ", $path));
        )+
        current_val
            .get($final_key)
            .expect(concat!("Missing string key: ", $final_key))
            .as_string()
            .expect(concat!("Value is not a string: ", $final_key))
            .to_string()
    }};

    ($base:expr, $key:literal) => {{
        $base
            .get($key)
            .expect(concat!("Missing key: ", $key))
            .as_string()
            .expect(concat!("Value is not a string: ", $key))
            .to_string()
    }};
}

/// The app a sign-in says it comes from. Any name does, and this is our own.
const CLIENT_APP_NAME: &str = "Impactor";
const CLIENT_BUNDLE_ID: &str = "dev.impactor.plumeimpactor";

/// `dviet40@icloud.com` -> `dv***@icloud.com`, so a log can be shared without
/// handing over the account name.
fn redact_email(email: &str) -> String {
    match email.split_once('@') {
        Some((local, domain)) => {
            let shown: String = local.chars().take(2).collect();
            format!("{shown}***@{domain}")
        }
        None => "***".to_string(),
    }
}

/// What the password is stretched from: its SHA-256, which accounts Apple still
/// keeps under the older `s2k_fo` scheme want written out as hex. We offer both
/// schemes and Apple's answer names the one in use; taken for `s2k`, such an
/// account answers "wrong password" (-22406) to the right one.
fn password_key(protocol: &str, password: &str) -> Vec<u8> {
    let digest = Sha256::digest(password.as_bytes());
    match protocol {
        "s2k_fo" => hex::encode(digest).into_bytes(),
        _ => digest.to_vec(),
    }
}

impl Account {
    pub async fn login(
        appleid_closure: impl Fn() -> Result<(String, String), String>,
        tfa_closure: impl Fn(TwoFactorRequest) -> Result<TwoFactorAction, String>,
        config: AnisetteConfiguration,
    ) -> Result<Account, Error> {
        let anisette = AnisetteData::new(config).await?;
        Account::login_with_anisette(appleid_closure, tfa_closure, anisette).await
    }

    pub async fn login_with_anisette<
        F: Fn() -> Result<(String, String), String>,
        G: Fn(TwoFactorRequest) -> Result<TwoFactorAction, String>,
    >(
        appleid_closure: F,
        tfa_closure: G,
        anisette: AnisetteData,
    ) -> Result<Account, Error> {
        let mut _self = Account::new_with_anisette(anisette)?;
        let (username, password) = appleid_closure().map_err(|e| {
            Error::AuthSrpWithMessage(0, format!("Failed to get Apple ID credentials: {}", e))
        })?;

        let mut response = _self.login_email_pass_retrying(&username, &password).await?;
        // Cached so the caller can be offered an SMS fallback even when a trusted
        // device handled the push. Fetched lazily the first time 2FA is needed.
        let mut trusted_phone_numbers: Vec<TrustedPhoneNumber> = Vec::new();
        // Whether the code Apple pushed on its own has been asked for already,
        // after a token request came back -22411. Once is enough: a second
        // -22411 after a verified code is a real failure, not this quirk.
        let mut pushed_code_asked = false;

        loop {
            match response {
                LoginState::NeedsDevice2FA => {
                    log::info!("[gsa] password accepted; asking Apple to push a 2FA code to trusted devices");
                    response = match _self.send_2fa_to_devices().await {
                        Ok(next) => next,
                        // Since the October 2026 changes Apple often pushes the
                        // code to trusted devices by itself during sign-in and
                        // then refuses the explicit push request (401/403). The
                        // code that already arrived is still the one to enter,
                        // so ask for it rather than failing the sign-in.
                        Err(Error::AuthSrpWithMessage(status, message))
                            if status == 401 || status == 403 =>
                        {
                            log::warn!(
                                "[gsa 2FA push] refused (HTTP {status}: {message}); \
                                 asking for the code Apple already sent"
                            );
                            LoginState::Needs2FAVerification
                        }
                        Err(other) => return Err(other),
                    };
                    if trusted_phone_numbers.is_empty() {
                        if let Ok(extras) = _self.get_auth_extras().await {
                            trusted_phone_numbers = extras.trusted_phone_numbers;
                        }
                    }
                }
                LoginState::Needs2FAVerification => {
                    log::info!("[gsa] 2FA push sent; waiting for the code to be entered");
                    if trusted_phone_numbers.is_empty() {
                        if let Ok(extras) = _self.get_auth_extras().await {
                            trusted_phone_numbers = extras.trusted_phone_numbers;
                        }
                    }
                    let request = TwoFactorRequest {
                        method: TwoFactorMethod::Device,
                        trusted_phone_numbers: trusted_phone_numbers.clone(),
                    };
                    match tfa_closure(request).map_err(|e| {
                        Error::AuthSrpWithMessage(0, format!("Failed to get 2FA code: {}", e))
                    })? {
                        TwoFactorAction::SubmitCode(code) => {
                            response = _self.verify_2fa(code).await?
                        }
                        TwoFactorAction::SendSms(id) => {
                            response = _self.send_sms_2fa_to_devices(id).await?
                        }
                    }
                }
                LoginState::NeedsSMS2FA => {
                    log::info!("[gsa] Apple wants SMS 2FA");
                    let mut already_sent = None;
                    if trusted_phone_numbers.is_empty() {
                        if let Ok(extras) = _self.get_auth_extras().await {
                            trusted_phone_numbers = extras.trusted_phone_numbers;
                            already_sent = extras.new_state;
                        }
                    }
                    response = match already_sent {
                        // Asking for the numbers made Apple send a code. Asking
                        // for another would make that one useless.
                        Some(state) => {
                            log::info!("[gsa] Apple has already sent the SMS code");
                            state
                        }
                        None => {
                            let id = trusted_phone_numbers.first().map(|p| p.id).unwrap_or(1);
                            _self.send_sms_2fa_to_devices(id).await?
                        }
                    };
                }
                LoginState::NeedsSMS2FAVerification(body) => {
                    let request = TwoFactorRequest {
                        method: TwoFactorMethod::Sms,
                        trusted_phone_numbers: trusted_phone_numbers.clone(),
                    };
                    match tfa_closure(request).map_err(|e| {
                        Error::AuthSrpWithMessage(
                            0,
                            format!("Failed to get SMS 2FA code: {}", e),
                        )
                    })? {
                        TwoFactorAction::SubmitCode(code) => {
                            response = _self.verify_sms_2fa(code, body).await?
                        }
                        TwoFactorAction::SendSms(id) => {
                            response = _self.send_sms_2fa_to_devices(id).await?
                        }
                    }
                }
                LoginState::NeedsLogin => {
                    log::info!("[gsa] 2FA verified; signing in again to obtain the session");
                    response = _self.login_email_pass_retrying(&username, &password).await?
                }
                LoginState::LoggedIn => {
                    // Apple can finish SRP without saying a second factor is due
                    // (no `au` in the reply) and still hold the session back
                    // until the code it pushed to trusted devices is verified:
                    // the first token request then fails with -22411. Ask for
                    // that token here, once, while the code entry can still be
                    // offered -- after this function returns there is nothing
                    // left to prompt with. Any other outcome is left for the
                    // caller's own token request to report.
                    if !pushed_code_asked {
                        if let Err(Error::AuthSrpWithMessage(-22411, message)) =
                            _self.get_app_token("com.apple.gs.xcode.auth").await
                        {
                            log::info!(
                                "[gsa] token held back ({message}); asking for the code pushed to trusted devices"
                            );
                            pushed_code_asked = true;
                            response = LoginState::Needs2FAVerification;
                            continue;
                        }
                    }

                    log::info!("[gsa] signed in");
                    return Ok(_self);
                }
                LoginState::NeedsExtraStep(step) => {
                    log::warn!("[gsa] Apple asks for an extra step: {step}");
                    if _self.get_pet().is_some() {
                        return Ok(_self);
                    } else {
                        return Err(Error::ExtraStep(step));
                    }
                }
            }
        }
    }

    /// Signs in, retrying when Apple answers with a busy page or a rate limit.
    ///
    /// The whole exchange is retried, not just the failed request: each attempt
    /// recomputes a fresh SRP ephemeral and anisette, so there is no half-used
    /// state to carry over. A real credential or protocol error is returned at
    /// once. Two kinds of refusal are retried, differently:
    ///
    /// * [`Error::AppleBusy`] -- a 5xx or an HTML page on some other status.
    ///   One quick retry only. Every request rides its own connection, so this
    ///   is not the per-connection limit; it is Apple's edge refusing this IP or
    ///   device identity, and hammering it only extends the block.
    /// * [`Error::RateLimited`] -- HTTP 429. Apple counts sign-in requests per
    ///   network and identity over a short window, and several Apple IDs signed
    ///   in within a minute or two trip it. The account is fine and so is the
    ///   identity; the request just came too soon. Wait a real interval (what
    ///   `Retry-After` says, or a growing default) and try again, twice. Five
    ///   seconds later is not a retry, it is another hit on the counter.
    ///
    /// A request that got no answer at all (connection reset or dropped,
    /// typically by a proxy) is not a refusal and is tried again twice, a few
    /// seconds apart.
    async fn login_email_pass_retrying(
        &mut self,
        username: &str,
        password: &str,
    ) -> Result<LoginState, Error> {
        const BUSY_BACKOFF: Duration = Duration::from_secs(5);
        /// Never sleep longer than this on Apple's say-so.
        const RATE_LIMIT_WAIT_CAP: Duration = Duration::from_secs(300);

        // Minimum waits before the second and third attempt after a 429. The
        // base is the user's: someone routing through a proxy pool can set it
        // near zero, since each attempt may leave from a different address.
        let base = crate::net::rate_limit_wait();
        let rate_limit_waits: [Duration; 2] = [base, base * 2];

        /// A connection that died mid-exchange (no answer at all) is tried
        /// again this many times, this far apart. It is the route failing --
        /// usually a proxy dropping the connection -- not Apple refusing, so a
        /// fresh exchange on a fresh connection tends to get through.
        const CONNECTION_RETRIES: usize = 2;
        const CONNECTION_RETRY_WAIT: Duration = Duration::from_secs(3);

        let mut busy_retried = false;
        let mut rate_limit_hits = 0usize;
        let mut connection_retries = 0usize;

        loop {
            match self.login_email_pass(username, password).await {
                Err(Error::Reqwest(e)) if e.is_connect() || e.is_request() || e.is_timeout() => {
                    let cause = super::error_chain(&e);
                    let through_proxy = crate::net::proxy().is_some();
                    if connection_retries >= CONNECTION_RETRIES {
                        return Err(Error::AuthSrpWithMessage(
                            -1,
                            if through_proxy {
                                format!(
                                    "The connection to Apple kept dropping during sign-in ({cause}). \
                                     This is not a wrong password: the proxy is closing the \
                                     connection. Try another proxy, or turn the proxy off in the \
                                     Connection tab."
                                )
                            } else {
                                format!(
                                    "The connection to Apple kept dropping during sign-in ({cause}). \
                                     This is not a wrong password. Check the network and try again."
                                )
                            },
                        ));
                    }
                    connection_retries += 1;
                    log::warn!(
                        "GSA connection lost ({cause}){}; signing in again in {}s (retry {connection_retries} of {CONNECTION_RETRIES})",
                        if through_proxy { " through the proxy" } else { "" },
                        CONNECTION_RETRY_WAIT.as_secs()
                    );
                    tokio::time::sleep(CONNECTION_RETRY_WAIT).await;
                }
                Err(Error::AppleBusy(detail)) => {
                    if busy_retried {
                        return Err(Error::AuthSrpWithMessage(
                            -1,
                            format!(
                                "Apple is refusing sign-in from this network or device identity \
                                 ({detail}). This is not a wrong password. Try from a different \
                                 network (for example a phone hotspot), or wait several hours \
                                 before trying again -- every retry extends the block."
                            ),
                        ));
                    }
                    log::warn!(
                        "GSA login refused ({detail}); retrying once in {}s",
                        BUSY_BACKOFF.as_secs()
                    );
                    busy_retried = true;
                    tokio::time::sleep(BUSY_BACKOFF).await;
                }
                Err(Error::RateLimited {
                    detail,
                    retry_after,
                }) => {
                    let Some(minimum) = rate_limit_waits.get(rate_limit_hits) else {
                        return Err(Error::AuthSrpWithMessage(
                            -1,
                            format!(
                                "Apple is rate limiting sign-ins from this network ({detail}). \
                                 This is not a wrong password and the account is not locked: \
                                 too many Apple IDs signed in close together. Wait a few minutes \
                                 before the next one."
                            ),
                        ));
                    };
                    rate_limit_hits += 1;

                    let wait = retry_after
                        .unwrap_or(Duration::ZERO)
                        .max(*minimum)
                        .min(RATE_LIMIT_WAIT_CAP);
                    log::warn!(
                        "GSA rate limited ({detail}); waiting {}s before attempt {} of {}{}",
                        wait.as_secs(),
                        rate_limit_hits + 1,
                        rate_limit_waits.len() + 1,
                        match retry_after {
                            Some(hint) => format!(" (Apple asked for {}s)", hint.as_secs()),
                            None => String::new(),
                        }
                    );
                    tokio::time::sleep(wait).await;
                }
                other => return other,
            }
        }
    }

    pub async fn login_email_pass(
        &mut self,
        username: &str,
        password: &str,
    ) -> Result<LoginState, Error> {
        let username_for_spd = username.to_string().to_lowercase();
        let srp_client = srp::Client::<G2048, Sha256>::new_with_options(false);
        let a: Vec<u8> = (0..32).map(|_| rand::random::<u8>()).collect();
        let a_pub = srp_client.compute_public_ephemeral(&a);

        let anisette = self.get_anisette().await;
        // The agent the anisette provider pairs with its client description,
        // so the request presents one consistent client.
        let user_agent = anisette.gsa_user_agent();

        let mut gsa_headers = HeaderMap::new();
        gsa_headers.insert(
            "Content-Type",
            HeaderValue::from_str("text/x-xml-plist").unwrap(),
        );
        gsa_headers.insert("Accept", HeaderValue::from_str("*/*").unwrap());
        gsa_headers.insert(
            "User-Agent",
            HeaderValue::from_str(&user_agent)
                .unwrap_or_else(|_| HeaderValue::from_static(GSA_USER_AGENT)),
        );
        gsa_headers.insert(
            "X-MMe-Client-Info",
            HeaderValue::from_str(&anisette.get_header("x-mme-client-info")?).unwrap(),
        );
        // Since 25 December 2026 Apple answers a sign-in that does not say which
        // app it comes from with -20970, "Your account information was entered
        // incorrectly", without looking at the account or the password.
        gsa_headers.insert(
            "X-Apple-Client-App-Name",
            HeaderValue::from_static(CLIENT_APP_NAME),
        );
        gsa_headers.insert(
            "X-Apple-I-Client-Bundle-Id",
            HeaderValue::from_static(CLIENT_BUNDLE_ID),
        );

        // What this attempt presents to Apple. The user agent is the field Apple
        // has been filtering on; the anisette machine token (X-Apple-I-MD-M)
        // and device id show whether provisioning actually produced an identity
        // -- a request without them is refused before credentials are checked.
        // Values that identify the machine are logged by presence only.
        log::info!(
            "[gsa SRP init] user={} ua={:?} client-info={:?} anisette: md-m={} device-id={} md={}",
            redact_email(&username_for_spd),
            user_agent,
            anisette
                .get_header("x-mme-client-info")
                .unwrap_or_else(|_| "<missing>".to_string()),
            anisette.get_header("x-apple-i-md-m").is_ok(),
            anisette.get_header("x-mme-device-id").is_ok(),
            anisette.get_header("x-apple-i-md").is_ok(),
        );

        let header = RequestHeader {
            version: "1.0.1".to_string(),
        };
        let init_body = InitRequestBody {
            a_pub: plist::Value::Data(a_pub),
            cpd: anisette.to_plist(true, false, false),
            operation: "init".to_string(),
            ps: vec!["s2k".to_string(), "s2k_fo".to_string()],
            username: username_for_spd.clone(),
        };

        let init_packet = InitRequest {
            header: header.clone(),
            request: init_body,
        };

        let mut buffer = Vec::new();
        plist::to_writer_xml(&mut buffer, &init_packet)?;

        let res = self
            .client
            .post(GSA_ENDPOINT)
            .headers(gsa_headers.clone())
            .body(buffer)
            .send()
            .await;

        let res = parse_response("SRP init", res).await?;
        check_error(&res)?;

        let salt = res.get("s").unwrap().as_data().unwrap();
        let b_pub = res.get("B").unwrap().as_data().unwrap();
        let iters = res.get("i").unwrap().as_signed_integer().unwrap();
        let c = res.get("c").unwrap().as_string().unwrap();

        let protocol = res.get("sp").and_then(|sp| sp.as_string()).unwrap_or("s2k");
        let password_key = password_key(protocol, &password);

        let mut password_buf = [0u8; 32];
        pbkdf2::pbkdf2::<hmac::Hmac<Sha256>>(
            &password_key,
            salt,
            iters as u32,
            &mut password_buf,
        )?;

        let verifier = srp_client
            .process_reply(&a, username_for_spd.as_bytes(), &password_buf, salt, b_pub)
            .unwrap();

        let challenge_body = ChallengeRequestBody {
            m: plist::Value::Data(verifier.proof().to_vec()),
            c: c.to_string(),
            cpd: anisette.to_plist(true, false, false),
            operation: "complete".to_string(),
            username: username_for_spd.clone(),
        };

        let challenge_packet = ChallengeRequest {
            header,
            request: challenge_body,
        };

        let mut buffer = Vec::new();
        plist::to_writer_xml(&mut buffer, &challenge_packet)?;

        gsa_headers.insert("Connection", HeaderValue::from_static("close"));

        let res = self
            .client
            .post(GSA_ENDPOINT)
            .headers(gsa_headers)
            .body(buffer)
            .send()
            .await;

        let res = parse_response("SRP complete", res).await?;
        check_error(&res)?;

        let m2 = res.get("M2").unwrap().as_data().unwrap();
        verifier.verify_server(m2).unwrap();

        let spd_encrypted = res.get("spd").unwrap().as_data().unwrap();
        let spd_decrypted = super::decrypt_cbc(&verifier, spd_encrypted);
        let mut spd: Dictionary = plist::from_bytes(&spd_decrypted).unwrap();

        if !spd.contains_key("appleId") {
            spd.insert(
                "appleId".to_string(),
                plist::Value::String(username_for_spd),
            );
        }

        self.spd = Some(spd);

        let status = res.get("Status").unwrap().as_dictionary().unwrap();
        if let Some(Value::String(auth_type)) = status.get("au") {
            return match auth_type.as_str() {
                "trustedDeviceSecondaryAuth" => Ok(LoginState::NeedsDevice2FA),
                "secondaryAuth" => Ok(LoginState::NeedsSMS2FA),
                other => Ok(LoginState::NeedsExtraStep(other.to_string())),
            };
        }

        // No `au`, but Apple already pushed a code to trusted devices and wants
        // it verified first (upstream Impactor 321eac4).
        if status.get("hsc").and_then(|v| v.as_signed_integer()) == Some(409) {
            log::info!("[gsa] SRP complete with hsc=409; asking for the code pushed to trusted devices");
            return Ok(LoginState::Needs2FAVerification);
        }

        Ok(LoginState::LoggedIn)
    }

    pub fn get_pet(&self) -> Option<String> {
        let base = self.spd.as_ref().unwrap();
        let token = base.get("t")?.as_dictionary()?;

        Some(plist_get_string!(token, "com.apple.gs.idms.pet", "token"))
    }

    pub fn get_name(&self) -> (String, String) {
        let base = self.spd.as_ref().unwrap();
        (plist_get_string!(base, "fn"), plist_get_string!(base, "ln"))
    }

    pub async fn get_anisette(&self) -> AnisetteData {
        let mut locked = self.anisette.lock().await;

        if locked.needs_refresh() {
            // A failed refresh used to panic, killing the login thread without
            // reporting anything. Keep the headers we already have instead: they
            // may still be inside their window, and if they are not, the request
            // fails with an error the caller can show.
            match locked.refresh().await {
                Ok(refreshed) => *locked = refreshed,
                Err(e) => log::warn!("Could not refresh anisette headers, reusing the current set: {e}"),
            }
        }

        locked.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_password_is_prepared_the_way_the_account_asks_for() {
        let hex = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(password_key("s2k", "abc"), hex::decode(hex).unwrap());
        assert_eq!(password_key("s2k_fo", "abc"), hex.as_bytes());
    }
}
