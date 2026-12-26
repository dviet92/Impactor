//! A console that follows the log as it is written, for the release build, which
//! has none of its own.
//!
//! It is a separate program reading the file. A console attached to this one
//! would take it down when closed.

use std::io;
use std::path::Path;

#[cfg(windows)]
pub fn open(log: &Path) -> io::Result<()> {
    use std::os::windows::process::CommandExt;

    const CREATE_NEW_CONSOLE: u32 = 0x10;
    // Handed over in the environment, so no path needs quoting.
    const FOLLOW: &str = "$Host.UI.RawUI.WindowTitle = 'Impactor log'; \
        Get-Content -LiteralPath $env:IMPACTOR_LOG -Tail 200 -Wait -Encoding UTF8 | Out-Host";

    std::process::Command::new("powershell.exe")
        .args(["-NoLogo", "-NoProfile", "-Command", FOLLOW])
        .env("IMPACTOR_LOG", log)
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
        .map(|_| ())
}

#[cfg(not(windows))]
pub fn open(_log: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
