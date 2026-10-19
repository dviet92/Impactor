use std::{
    env, fs,
    path::{Path, PathBuf},
};

use iced::window;

use crate::appearance;

pub(crate) fn default_settings() -> iced::Settings {
    iced::Settings {
        default_font: appearance::p_font(),
        default_text_size: appearance::THEME_FONT_SIZE.into(),
        fonts: appearance::load_fonts(),
        ..Default::default()
    }
}

pub(crate) fn default_window_settings() -> window::Settings {
    #[cfg(target_os = "macos")]
    let platform_specific = window::settings::PlatformSpecific {
        titlebar_transparent: true,
        title_hidden: true,
        fullsize_content_view: true,
        ..Default::default()
    };

    #[cfg(target_os = "linux")]
    let platform_specific = window::settings::PlatformSpecific {
        application_id: String::from("dev.khcrysalis.PlumeImpactor"),
        ..Default::default()
    };

    #[cfg(target_os = "windows")]
    let platform_specific = window::settings::PlatformSpecific::default();

    window::Settings {
        // Sized to fit the installer screen (the tallest) without scrolling.
        size: iced::Size::new(575.0, 475.0),
        position: window::Position::Centered,
        exit_on_close_request: false,
        resizable: false,
        icon: Some(load_window_icon()),
        platform_specific: platform_specific,
        ..Default::default()
    }
}

fn load_window_icon() -> window::Icon {
    let bytes = include_bytes!(
        "../../../package/linux/icons/hicolor/64x64/apps/dev.khcrysalis.PlumeImpactor.png"
    );
    let image = image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
        .expect("Failed to load icon bytes")
        .to_rgba8();
    let (width, height) = image.dimensions();
    window::icon::from_rgba(image.into_raw(), width, height).unwrap()
}

/// The anisette state directory for an identity group, or the machine-wide one.
///
/// Every sign-in carries a device fingerprint built from the `state.plist` in
/// this directory: `X-Mme-Device-Id` is a UUID over the random
/// `keychain_identifier` stored in it, `X-Apple-I-MD-LU` is a hash of the same
/// bytes, and `X-Apple-I-MD-M` comes from the ADI provisioning kept alongside.
///
/// `None` is the machine identity, kept directly in the data directory as it
/// always has been, so accounts signed in before grouping existed keep
/// working. `Some(n)` is `anisette/group-n/`: a separate fingerprint shared by
/// up to the "max Apple IDs per identity" setting's worth of Apple IDs. A directory with no
/// `state.plist` yet is provisioned by omnisette on first use, which is the
/// slow, failure-prone step -- hence groups rather than one identity per
/// account. Which one an account uses is recorded on the account itself
/// ([`plume_store::GsaAccount::identity_group`]) and must not change after
/// sign-in, because Apple binds the issued tokens to the fingerprint.
pub fn get_anisette_path(group: Option<u32>) -> PathBuf {
    match group {
        None => get_data_path(),
        Some(group) => {
            let dir = get_data_path()
                .join("anisette")
                .join(format!("group-{group}"));
            fs::create_dir_all(&dir).ok();
            dir
        }
    }
}

/// The anisette profile every new sign-in uses: an identity provisioned on the
/// default server (`ani.sidestore.app`) as a Windows iTunes client
/// ([`plume_core::WINDOWS_CLIENT_INFO`]), as upstream Impactor 2.7.1 does.
///
/// From 12 October 2026 Apple refuses sign-ins through identities provisioned
/// claiming a Mac (-80045), which is every original `anisette/` identity.
/// `ani.jkcoxson.com` ([`plume_core::WINDOWS_ANISETTE_URL_V3`]) was tried for
/// this profile first, but provisioning there mostly timed out and sign-ins
/// were refused with -22421. Accounts signed in before that keep their
/// original identity and source -- their stored tokens still sign apps, and
/// moving them would mean a new device to Apple and a fresh two-factor code
/// for each. Only a sign-in, new or repeated, puts an account on this profile.
pub const SIGN_IN_ANISETTE_PROFILE: &str = "windows";

/// The anisette configuration an account signs through.
pub fn anisette_config(account: &plume_store::GsaAccount) -> plume_core::AnisetteConfiguration {
    anisette_config_for(account.anisette_profile(), account.identity_group())
}

/// The anisette configuration for a profile and identity group.
///
/// Each profile keeps its own `state.plist` files: an identity is provisioned
/// against one server and means nothing to another, and overwriting the
/// original files would cut off every account still signing with them. The
/// original profile stays exactly where it always was ([`get_anisette_path`]);
/// `"windows"` lives under `anisette-windows/`, as `machine/` for the
/// ungrouped identity and `group-n/` for the shared ones.
pub fn anisette_config_for(
    profile: Option<&str>,
    group: Option<u32>,
) -> plume_core::AnisetteConfiguration {
    let config = plume_core::AnisetteConfiguration::default();

    match profile {
        Some(SIGN_IN_ANISETTE_PROFILE) => {
            let dir = get_data_path().join("anisette-windows").join(match group {
                Some(group) => format!("group-{group}"),
                None => "machine".to_string(),
            });
            fs::create_dir_all(&dir).ok();

            config
                .set_client_info(Some(plume_core::WINDOWS_CLIENT_INFO.to_string()))
                .set_configuration_path(dir)
        }
        // `None`, or a profile this build does not know: the original source,
        // which is at least where every account from before profiles lives.
        _ => config.set_configuration_path(get_anisette_path(group)),
    }
}

pub fn get_data_path() -> PathBuf {
    let base = if cfg!(windows) {
        env::var("APPDATA").unwrap()
    } else {
        env::var("XDG_CONFIG_HOME").unwrap_or_else(|_| {
            env::var("HOME").unwrap() + "/.config"
        })
    };

    let dir = Path::new(&base).join("PlumeImpactor");

    fs::create_dir_all(&dir).ok();

    dir
}
