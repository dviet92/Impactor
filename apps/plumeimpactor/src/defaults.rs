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

/// Where the identity of an account with this profile and number is kept under
/// the data directory `data`. The only place that knows the layout: signing,
/// new sign-ins and moving accounts between computers all have to agree on it.
pub fn anisette_dir(data: &Path, profile: Option<&str>, group: Option<u32>) -> PathBuf {
    match (profile, group) {
        (Some(profile @ (MAC_ANISETTE_PROFILE | WINDOWS_ANISETTE_PROFILE)), group) => data
            .join(format!("anisette-{profile}"))
            .join(match group {
                Some(group) => format!("group-{group}"),
                None => "machine".to_string(),
            }),
        (_, None) => data.to_path_buf(),
        (_, Some(group)) => data.join("anisette").join(format!("group-{group}")),
    }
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
/// working. `Some(n)` is `anisette/group-n/`, the identity some accounts from
/// before the sign-in profiles shared. A directory with no `state.plist` yet
/// is provisioned by omnisette on first use. Which one an account uses is
/// recorded on the account itself ([`plume_store::GsaAccount::identity_group`])
/// and must not change after sign-in, because Apple binds the issued tokens to
/// the fingerprint.
pub fn get_anisette_path(group: Option<u32>) -> PathBuf {
    let dir = anisette_dir(&get_data_path(), None, group);
    fs::create_dir_all(&dir).ok();
    dir
}

/// The anisette profile every new sign-in uses: an identity from the Mac-backed
/// server [`plume_core::MAC_ANISETTE_URL_V3`], sent with the server's own Mac
/// client info -- what upstream Impactor 2.7.2 does.
///
/// From 12 October 2026 Apple refuses sign-ins through identities whose claim
/// does not match where they came from (-80045), which is every original
/// `anisette/` identity (Android libraries claiming a Mac). The fix that
/// followed, [`WINDOWS_ANISETTE_PROFILE`], stopped working for new sign-ins
/// around 23 October. Accounts signed in before keep their profile and
/// identity -- their stored tokens still sign apps, and moving them would mean
/// a new device to Apple and a fresh two-factor code for each. Only a
/// sign-in, new or repeated, puts an account on this profile.
pub const SIGN_IN_ANISETTE_PROFILE: &str = MAC_ANISETTE_PROFILE;

/// Identities from [`plume_core::MAC_ANISETTE_URL_V3`], under `anisette-mac/`.
pub const MAC_ANISETTE_PROFILE: &str = "mac";

/// Identities from `ani.sidestore.app` provisioned as a Windows iTunes client
/// ([`plume_core::WINDOWS_CLIENT_INFO`], upstream Impactor 2.7.1), under
/// `anisette-windows/`. New sign-ins used it from 19 to 26 October 2026; kept
/// so accounts signed in then go on signing with their identity.
pub const WINDOWS_ANISETTE_PROFILE: &str = "windows";

/// The identity number a new sign-in through `profile` uses: `from` (what the
/// account store proposes, see
/// [`plume_store::AccountStore::identity_for_new_sign_in`]) or the first one
/// after it whose identity does not exist yet.
///
/// The store only knows numbers held by accounts. An identity can be on disk
/// without one -- its account removed, or its sign-in failed after the
/// identity was created -- and handing it out again would put a second Apple
/// ID on a device Apple has already seen.
pub fn unused_identity(profile: &str, from: u32) -> u32 {
    unused_identity_in(&get_data_path(), Some(profile), from)
}

/// [`unused_identity`] for any profile, under the data directory `data`.
pub fn unused_identity_in(data: &Path, profile: Option<&str>, from: u32) -> u32 {
    let mut identity = from;
    while anisette_dir(data, profile, Some(identity))
        .join("state.plist")
        .exists()
    {
        identity += 1;
    }
    identity
}

/// Where the log goes; see `init_logging` in `main.rs`.
pub fn log_path() -> PathBuf {
    get_data_path().join("impactor.log")
}

/// The file that marks an identity Apple does not know (-29004), next to its
/// `state.plist`. On disk rather than in the account store because most such
/// identities belong to no account.
const REFUSED_MARK: &str = "refused";

/// Puts the identity in `dir` out of use for sign-ins, for good. Accounts
/// already on it go on signing with it.
pub fn mark_identity_refused(dir: &Path) -> std::io::Result<()> {
    fs::write(dir.join(REFUSED_MARK), "")
}

pub fn is_identity_refused(dir: &Path) -> bool {
    dir.join(REFUSED_MARK).exists()
}

/// Whether the identity in `dir` was provisioned with the serial number new
/// ones get. Apple turns down new sign-ins under nearly all that had none
/// (-29004), and all that send one it has blocked since (-20970). False if
/// there is no identity there.
pub fn identity_has_current_serial(dir: &Path) -> bool {
    plist::from_file::<_, plist::Dictionary>(dir.join("state.plist"))
        .is_ok_and(|state| {
            state.get("serial").and_then(|serial| serial.as_string())
                == Some(plume_core::ANISETTE_SERIAL)
        })
}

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
/// a named profile lives under `anisette-<profile>/`, as `machine/` for the
/// machine-wide identity and `group-n/` for numbered ones.
pub fn anisette_config_for(
    profile: Option<&str>,
    group: Option<u32>,
) -> plume_core::AnisetteConfiguration {
    let config = plume_core::AnisetteConfiguration::default();
    let profile_dir = |profile: &str| {
        let dir = anisette_dir(&get_data_path(), Some(profile), group);
        fs::create_dir_all(&dir).ok();
        dir
    };

    match profile {
        Some(MAC_ANISETTE_PROFILE) => config
            .set_anisette_url_v3(plume_core::MAC_ANISETTE_URL_V3.to_string())
            .set_configuration_path(profile_dir(MAC_ANISETTE_PROFILE)),
        Some(WINDOWS_ANISETTE_PROFILE) => config
            .set_client_info(Some(plume_core::WINDOWS_CLIENT_INFO.to_string()))
            .set_configuration_path(profile_dir(WINDOWS_ANISETTE_PROFILE)),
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
