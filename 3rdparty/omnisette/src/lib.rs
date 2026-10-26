//! A library to generate "anisette" data. Docs are coming soon.
//!
//! If you want an async API, enable the `async` feature.
//!
//! If you want remote anisette, make sure the `remote-anisette` feature is enabled. (it's currently on by default)

use crate::adi_proxy::{ADIProxyAnisetteProvider, ConfigurableADIProxy};
use crate::anisette_headers_provider::AnisetteHeadersProvider;
use adi_proxy::ADIError;
use std::io;
use std::path::PathBuf;
use thiserror::Error;

pub mod adi_proxy;
pub mod anisette_headers_provider;
pub mod store_services_core;

#[cfg(feature = "remote-anisette-v3")]
mod apple_connection;
#[cfg(feature = "remote-anisette-v3")]
pub mod remote_anisette_v3;

#[allow(dead_code)]
pub struct AnisetteHeaders;

#[allow(dead_code)]
#[derive(Debug, Error)]
pub enum AnisetteError {
    #[allow(dead_code)]
    #[error("Unsupported device")]
    UnsupportedDevice,
    #[error("Invalid argument {0}")]
    InvalidArgument(String),
    #[error("Anisette not provisioned!")]
    AnisetteNotProvisioned,
    #[error("Anisette provisioning failed: {0}")]
    ProvisioningFailed(String),
    /// The anisette server gave up waiting mid-exchange. Its own doing, not the
    /// account's or the identity's, and it clears on a retry -- kept apart from
    /// `ProvisioningFailed` so callers can back off and try again instead of
    /// reporting a failure to the user.
    #[error("the anisette server timed out while creating this device identity")]
    ProvisioningTimeout,
    #[error("Plist serialization error {0}")]
    PlistError(#[from] plist::Error),
    #[error("Request Error {0}")]
    ReqwestError(#[from] reqwest::Error),
    #[cfg(feature = "remote-anisette-v3")]
    #[error("Provisioning socket error {0}")]
    WsError(#[from] tokio_tungstenite::tungstenite::error::Error),
    #[cfg(feature = "remote-anisette-v3")]
    #[error("JSON error {0}")]
    SerdeError(#[from] serde_json::Error),
    #[error("IO error {0}")]
    IOError(#[from] io::Error),
    #[error("ADI error {0}")]
    ADIError(#[from] ADIError),
    #[error("Invalid library format")]
    InvalidLibraryFormat,
    #[error("Misc")]
    Misc,
    #[error("Missing Libraries")]
    MissingLibraries,
    #[error("{0}")]
    Anyhow(#[from] anyhow::Error),
}

/// The user's proxy, as set by the application (through
/// `plume_core::net::configure`).
///
/// Provisioning no longer goes through it: each round trip to Apple happens
/// inside the anisette server's time limit, and the extra hop made creating an
/// identity time out. It is kept here, with [`apply_proxy`], so routing
/// provisioning through it again is a one-line change.
static PROXY: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

pub fn set_proxy(url: Option<String>) {
    if let Ok(mut guard) = PROXY.write() {
        *guard = url;
    }
}

pub fn proxy() -> Option<String> {
    PROXY.read().ok().and_then(|guard| guard.clone())
}

/// Routes a client builder through the configured proxy, if any.
#[allow(dead_code)]
pub(crate) fn apply_proxy(
    builder: reqwest::ClientBuilder,
) -> Result<reqwest::ClientBuilder, reqwest::Error> {
    match proxy() {
        Some(url) => Ok(builder.proxy(reqwest::Proxy::all(url)?)),
        None => Ok(builder),
    }
}

pub const DEFAULT_ANISETTE_URL: &str = "https://ani.f1sh.me/";

pub const DEFAULT_ANISETTE_URL_V3: &str = "https://ani.sidestore.app";

/// An anisette v3 server backed by real Macs, which advertises a Mac `akd`
/// client from `/v3/client_info`. What upstream Impactor 2.7.2 (7f98856) made
/// its default after the Windows claim through [`DEFAULT_ANISETTE_URL_V3`]
/// stopped working for some sign-ins; its identities are sent with the
/// server's own client info (d042f03).
///
/// Not the default here: [`DEFAULT_ANISETTE_URL_V3`] stays what accounts from
/// before profiles were provisioned against, since their tokens only work
/// with those identities.
pub const MAC_ANISETTE_URL_V3: &str = "https://mac-ani.jkcoxson.com";

/// An anisette v3 server whose identities are provisioned as a Windows (iTunes)
/// client, and which advertises that same client from `/v3/client_info`.
///
/// Not used by default any more: sign-ins through it were refused with -22421
/// and provisioning on it mostly ended in `{"result":"Timeout"}` (October 2026).
/// The Windows claim now goes through [`DEFAULT_ANISETTE_URL_V3`] instead, with
/// [`WINDOWS_CLIENT_INFO`] (upstream Impactor 88e0f3c).
pub const WINDOWS_ANISETTE_URL_V3: &str = "https://ani.jkcoxson.com";

/// The client an identity is provisioned as when a configuration asks for a
/// Windows claim (see [`AnisetteConfiguration::set_client_info`]).
///
/// Since 12 October 2026 Apple refuses a sign-in whose identity was provisioned
/// claiming a Mac (-80045). Upstream Impactor (321eac4, 88e0f3c) moved
/// `midStartProvisioning` / `midFinishProvisioning` to this Windows iTunes
/// client while keeping the Mac `akd` claim for `lookup`.
pub const WINDOWS_CLIENT_INFO: &str =
    "<PC> <Windows;6.2(0,0);9200> <com.apple.AuthKit/1 (com.apple.iTunes/12.12.4.1)>";

#[derive(Clone, Debug)]
pub struct AnisetteConfiguration {
    anisette_url: String,
    anisette_url_v3: String,
    configuration_path: PathBuf,
    macos_serial: String,
    /// Replaces the client the remote server advertises, for provisioning and
    /// for the `X-Mme-Client-Info` handed on to sign-in. `None` keeps the
    /// server's own claim, which is what every identity from before profiles
    /// was provisioned with.
    client_info: Option<String>,
}

impl Default for AnisetteConfiguration {
    fn default() -> Self {
        AnisetteConfiguration::new()
    }
}

impl AnisetteConfiguration {
    pub fn new() -> AnisetteConfiguration {
        AnisetteConfiguration {
            anisette_url: DEFAULT_ANISETTE_URL.to_string(),
            anisette_url_v3: DEFAULT_ANISETTE_URL_V3.to_string(),
            configuration_path: PathBuf::new(),
            macos_serial: "0".to_string(),
            client_info: None,
        }
    }

    pub fn client_info(&self) -> Option<&str> {
        self.client_info.as_deref()
    }

    pub fn set_client_info(mut self, client_info: Option<String>) -> AnisetteConfiguration {
        self.client_info = client_info;
        self
    }

    pub fn anisette_url(&self) -> &String {
        &self.anisette_url
    }

    pub fn anisette_url_v3(&self) -> &String {
        &self.anisette_url_v3
    }

    pub fn set_anisette_url_v3(mut self, anisette_url_v3: String) -> AnisetteConfiguration {
        self.anisette_url_v3 = anisette_url_v3;
        self
    }

    pub fn configuration_path(&self) -> &PathBuf {
        &self.configuration_path
    }

    pub fn set_anisette_url(mut self, anisette_url: String) -> AnisetteConfiguration {
        self.anisette_url = anisette_url;
        self
    }

    pub fn set_macos_serial(mut self, macos_serial: String) -> AnisetteConfiguration {
        self.macos_serial = macos_serial;
        self
    }

    pub fn set_configuration_path(mut self, configuration_path: PathBuf) -> AnisetteConfiguration {
        self.configuration_path = configuration_path;
        self
    }
}

pub enum AnisetteHeadersProviderType {
    Local,
    Remote,
}

pub struct AnisetteHeadersProviderRes {
    pub provider: Box<dyn AnisetteHeadersProvider>,
    pub provider_type: AnisetteHeadersProviderType,
}

impl AnisetteHeadersProviderRes {
    pub fn local(provider: Box<dyn AnisetteHeadersProvider>) -> AnisetteHeadersProviderRes {
        AnisetteHeadersProviderRes {
            provider,
            provider_type: AnisetteHeadersProviderType::Local,
        }
    }

    pub fn remote(provider: Box<dyn AnisetteHeadersProvider>) -> AnisetteHeadersProviderRes {
        AnisetteHeadersProviderRes {
            provider,
            provider_type: AnisetteHeadersProviderType::Remote,
        }
    }
}

impl AnisetteHeaders {
    pub fn get_anisette_headers_provider(
        configuration: AnisetteConfiguration,
    ) -> Result<AnisetteHeadersProviderRes, AnisetteError> {
        // TODO: handle Err because it will just go to remote anisette and not tell the user anything
        if let Ok(ssc_anisette_headers_provider) =
            AnisetteHeaders::get_ssc_anisette_headers_provider(configuration.clone())
        {
            return Ok(ssc_anisette_headers_provider);
        }

        #[cfg(feature = "remote-anisette-v3")]
        return Ok(AnisetteHeadersProviderRes::remote(Box::new(
            remote_anisette_v3::RemoteAnisetteProviderV3::new(
                configuration.anisette_url_v3,
                configuration.configuration_path.clone(),
                configuration.macos_serial.clone(),
                configuration.client_info.clone(),
            ),
        )));
    }

    pub fn get_ssc_anisette_headers_provider(
        configuration: AnisetteConfiguration,
    ) -> Result<AnisetteHeadersProviderRes, AnisetteError> {
        let mut ssc_adi_proxy = store_services_core::StoreServicesCoreADIProxy::new(
            configuration.configuration_path(),
        )?;
        let config_path = configuration.configuration_path();
        ssc_adi_proxy.set_provisioning_path(config_path.to_str().ok_or(
            AnisetteError::InvalidArgument("configuration.configuration_path".to_string()),
        )?)?;
        Ok(AnisetteHeadersProviderRes::local(Box::new(
            ADIProxyAnisetteProvider::new(ssc_adi_proxy, config_path.to_path_buf())?,
        )))
    }
}

#[cfg(test)]
mod tests {
    use log::LevelFilter;
    use simplelog::{ColorChoice, ConfigBuilder, TermLogger, TerminalMode};

    pub fn init_logger() {
        if TermLogger::init(
            LevelFilter::Trace,
            ConfigBuilder::new()
                .set_target_level(LevelFilter::Error)
                .add_filter_allow_str("omnisette")
                .build(),
            TerminalMode::Mixed,
            ColorChoice::Auto,
        )
        .is_ok()
        {}
    }

    #[cfg(not(feature = "async"))]
    #[test]
    fn fetch_anisette_auto() -> Result<()> {
        use crate::{AnisetteConfiguration, AnisetteHeaders};
        use log::info;
        use std::path::PathBuf;

        crate::tests::init_logger();

        let mut provider = AnisetteHeaders::get_anisette_headers_provider(
            AnisetteConfiguration::new()
                .set_configuration_path(PathBuf::new().join("anisette_test")),
        )?;
        info!(
            "Headers: {:?}",
            provider.provider.get_authentication_headers()?
        );
        Ok(())
    }
}
