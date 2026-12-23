//! Updating the program to the newest build GitHub Actions has published.
//!
//! Every push to `main` is built and released by `.github/workflows/publish.yml`
//! as `build-<n>`, next to a `latest.json` naming its number, size and hash.
//! The program looks at that file, offers a newer build, and on a click
//! downloads it, puts it in place of the running file and starts it.
//! `accounts.json` and everything else in the data folder is not touched.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

/// The number of this build. `None` when built by hand: such a build is ahead
/// of what is published as often as behind it, so it never updates itself.
const BUILD: Option<&str> = option_env!("IMPACTOR_BUILD");

/// Where builds are published. Set when compiling, to try an update out
/// against a local server.
const RELEASES: &str = match option_env!("IMPACTOR_RELEASES") {
    Some(url) => url,
    None => "https://github.com/dviet92/Impactor/releases",
};

/// The file name a build is published under, whatever it is called here.
const PUBLISHED_NAME: &str = "plumeimpactor.exe";

/// Tells the new program that the old one is still on its way out.
const UPDATED_ARG: &str = "--updated";

const CHECK_EVERY: Duration = Duration::from_secs(4 * 60 * 60);
const RETRY_AFTER: Duration = Duration::from_secs(15 * 60);

/// A published build, as `latest.json` describes it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct Release {
    pub build: u64,
    size: u64,
    sha256: String,
}

#[derive(Debug, Clone)]
pub enum Message {
    Found(Release),
    /// The button: download it, or restart into it once downloaded.
    Go,
    Downloaded(Result<(), String>),
}

/// How far along the update on offer is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Offered,
    Downloading,
    /// Downloaded and checked, waiting for a moment to restart.
    Ready,
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct Update {
    pub release: Release,
    pub step: Step,
}

/// The version for people, e.g. `2.6.0 build 12`.
pub fn version() -> String {
    match BUILD {
        Some(build) => format!("{} build {build}", env!("CARGO_PKG_VERSION")),
        None => env!("CARGO_PKG_VERSION").to_string(),
    }
}

pub fn was_updated_from_args() -> bool {
    std::env::args().any(|arg| arg == UPDATED_ARG)
}

fn current_build() -> Option<u64> {
    BUILD?.parse().ok()
}

/// Looks for a newer build now and every few hours, on a thread of its own,
/// calling `found` for each look that turns one up. Does nothing in a build
/// that has no number, or where no builds are published for.
pub fn watch(found: impl Fn(Release) + Send + 'static) {
    let Some(current) = current_build().filter(|_| cfg!(windows)) else {
        return;
    };
    std::thread::spawn(move || {
        loop {
            let wait = match latest() {
                Ok(Some(release)) if release.build > current => {
                    log::info!("[update] build {} is out, this is {current}", release.build);
                    found(release);
                    CHECK_EVERY
                }
                Ok(_) => CHECK_EVERY,
                Err(error) => {
                    log::warn!("[update] could not look for a newer build: {error}");
                    RETRY_AFTER
                }
            };
            std::thread::sleep(wait);
        }
    });
}

fn client(timeout: Duration) -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .https_only(RELEASES.starts_with("https://"))
        .user_agent("Impactor")
        .timeout(timeout)
        .build()
        .map_err(|e| e.to_string())
}

/// The newest published build; `None` while there is none.
fn latest() -> Result<Option<Release>, String> {
    let response = client(Duration::from_secs(30))?
        .get(format!("{RELEASES}/latest/download/latest.json"))
        .send()
        .map_err(|e| e.to_string())?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    response
        .error_for_status()
        .and_then(|response| response.json())
        .map(Some)
        .map_err(|e| e.to_string())
}

/// Downloads `release` and leaves it, checked, next to the running program.
pub fn download(release: &Release) -> Result<(), String> {
    let url = format!("{RELEASES}/download/build-{}/{PUBLISHED_NAME}", release.build);
    let contents = client(Duration::from_secs(15 * 60))?
        .get(url)
        .send()
        .and_then(|response| response.error_for_status())
        .and_then(|response| response.bytes())
        .map_err(|e| e.to_string())?;
    verify(release, &contents)?;

    let staged = beside(&program()?, "new");
    std::fs::write(&staged, &contents).map_err(|e| format!("{}: {e}", staged.display()))
}

/// Refuses anything but the very file `latest.json` describes.
fn verify(release: &Release, contents: &[u8]) -> Result<(), String> {
    let hash: String = Sha256::digest(contents)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if contents.len() as u64 != release.size || !hash.eq_ignore_ascii_case(&release.sha256) {
        return Err("the downloaded file is damaged".to_string());
    }
    Ok(())
}

/// Puts the downloaded build in place and starts it. The caller exits right
/// after; until then the new program waits.
pub fn restart_into_new() -> Result<(), String> {
    let program = program()?;
    swap(&program).map_err(|e| format!("{}: {e}", program.display()))?;
    std::process::Command::new(&program)
        .arg(UPDATED_ARG)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("{}: {e}", program.display()))
}

fn program() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| e.to_string())
}

/// `dir/name.exe` -> `dir/name.<tag>.exe`.
fn beside(program: &Path, tag: &str) -> PathBuf {
    program.with_extension(format!("{tag}.exe"))
}

/// Swaps the staged file in. Windows does not let a running program be
/// overwritten but does let it be renamed, which also leaves the previous
/// build at `name.old.exe` to go back to by hand.
fn swap(program: &Path) -> io::Result<()> {
    let (staged, old) = (beside(program, "new"), beside(program, "old"));
    // Before anything is moved: without it there is nothing to swap in.
    std::fs::metadata(&staged)?;
    match std::fs::remove_file(&old) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    std::fs::rename(program, &old)?;
    std::fs::rename(&staged, program).inspect_err(|_| {
        if let Err(e) = std::fs::rename(&old, program) {
            log::error!("[update] could not put the running build back: {e}");
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_file_that_was_published_is_accepted() {
        let release: Release = serde_json::from_str(
            r#"{"build": 12, "size": 3,
                "sha256": "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD",
                "added_later": true}"#,
        )
        .unwrap();
        assert_eq!(release.build, 12);
        assert!(verify(&release, b"abc").is_ok());
        assert!(verify(&release, b"abd").is_err());
        assert!(verify(&release, b"").is_err());
    }

    #[test]
    fn the_new_file_takes_the_place_of_the_program_and_the_old_one_stays() {
        let dir = std::env::temp_dir().join(format!("plume_update_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("My Tool 2.6.exe");
        let read = |path: &Path| std::fs::read_to_string(path).ok();
        std::fs::write(&program, "one").unwrap();

        // Nothing downloaded: nothing moves.
        assert!(swap(&program).is_err());
        assert_eq!(read(&program).as_deref(), Some("one"));

        for (new, old) in [("two", "one"), ("three", "two")] {
            std::fs::write(beside(&program, "new"), new).unwrap();
            swap(&program).unwrap();
            assert_eq!(read(&program).as_deref(), Some(new));
            assert_eq!(read(&dir.join("My Tool 2.6.old.exe")).as_deref(), Some(old));
            assert_eq!(read(&dir.join("My Tool 2.6.new.exe")), None);
        }

        std::fs::remove_dir_all(&dir).ok();
    }
}
