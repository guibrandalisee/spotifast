//! Windows: Spotifast as the handler of `spotify:` links.
//!
//! The installer registers the scheme once. A copy run from a zip or a
//! local build has no installer, and the official client takes the scheme
//! back whenever it starts. With the "Open Spotify links in Spotifast"
//! setting on, every launch checks that the scheme still names this
//! executable and writes it again if it does not, for this user only
//! (`HKCU\Software\Classes`), as the installer does. A link that arrives
//! while Spotifast runs reaches the running instance through
//! [`crate::single_instance`].
//!
//! Windows ignores the scheme key when the user picked a handler in
//! Settings > Apps > Default apps; that choice cannot be made by a program,
//! so Spotifast also registers itself there as a candidate.
//!
//! `https://open.spotify.com` links belong to the browser: Windows gives no
//! desktop program an https address without the site's consent.

use std::path::Path;

/// The scheme's own key, shared with whatever else opens Spotify links.
pub const SCHEME_KEY: &str = r"Software\Classes\spotify";
/// Spotifast's programmatic identifier, which Default apps lists.
pub const PROG_ID: &str = "Spotifast.spotify";
/// Where Default apps finds Spotifast's capabilities.
pub const CAPABILITIES_KEY: &str = r"Software\Spotifast\Capabilities";

/// The command Windows runs for a link: the executable, then the link.
pub fn open_command(exe: &Path) -> String {
    format!("\"{}\" \"%1\"", exe.display())
}

/// The icon Windows shows for the scheme: the executable's first icon.
pub fn icon(exe: &Path) -> String {
    format!("\"{}\",0", exe.display())
}

/// Whether a registered open command runs `exe`. Paths on Windows compare
/// without regard to case or slash direction, and the command may or may
/// not quote the executable.
pub fn runs(command: &str, exe: &Path) -> bool {
    let program = command.trim_start();
    let program = match program.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(""),
        None => program.split_whitespace().next().unwrap_or(""),
    };
    let normal = |text: &str| text.replace('/', "\\").to_lowercase();
    !program.is_empty() && normal(program) == normal(&exe.display().to_string())
}

/// Who opens `spotify:` links now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Handler {
    /// This executable.
    Spotifast,
    /// Another program; the command it registered.
    Other(String),
    /// Nothing is registered.
    Nobody,
}

/// Reads who handles the scheme, given the registered open command.
pub fn handler_for(command: Option<&str>, exe: &Path) -> Handler {
    match command {
        Some(command) if runs(command, exe) => Handler::Spotifast,
        Some(command) => Handler::Other(command.to_owned()),
        None => Handler::Nobody,
    }
}

/// Makes Spotify links open in this copy of Spotifast, unless they already
/// do. Never blocks the interface: the registry and the shell's change
/// notice run on a thread of their own.
pub fn claim_in_background() {
    #[cfg(windows)]
    std::thread::Builder::new()
        .name("spotify-links".into())
        .spawn(|| match win::claim() {
            Ok(true) => log::info!("Spotify links now open in Spotifast"),
            Ok(false) => {}
            Err(error) => log::warn!("unable to register for Spotify links: {error}"),
        })
        .map(drop)
        .unwrap_or_else(|error| log::warn!("unable to register for Spotify links: {error}"));
}

/// Gives the scheme back: removes it while it still names this copy. The
/// official client registers it again on its next start.
pub fn release_in_background() {
    #[cfg(windows)]
    std::thread::Builder::new()
        .name("spotify-links".into())
        .spawn(|| {
            if let Err(error) = win::release() {
                log::warn!("unable to unregister Spotify links: {error}");
            }
        })
        .map(drop)
        .unwrap_or_else(|error| log::warn!("unable to unregister Spotify links: {error}"));
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteTreeW, RegGetValueW, RegSetKeyValueW,
    };
    use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};

    fn wide(text: &str) -> Vec<u16> {
        std::ffi::OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn check(status: u32) -> std::io::Result<()> {
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(std::io::Error::from_raw_os_error(status as i32))
        }
    }

    /// A string value under HKCU; `""` names the key's default value.
    fn read(key: &str, name: &str) -> Option<String> {
        let key = wide(key);
        let name = wide(name);
        let mut buffer = vec![0u16; 1024];
        let mut bytes = (buffer.len() * 2) as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let len = (bytes as usize / 2).saturating_sub(1);
        Some(String::from_utf16_lossy(&buffer[..len]))
    }

    /// Writes a string value under HKCU, creating the key.
    fn write(key: &str, name: &str, value: &str) -> std::io::Result<()> {
        let key = wide(key);
        let name = wide(name);
        let value = wide(value);
        // RegSetKeyValueW creates the subkey when it is missing.
        check(unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
            )
        })
    }

    fn exe() -> std::io::Result<std::path::PathBuf> {
        let exe = std::env::current_exe()?;
        // Keep the plain path Windows shows, not the \\?\ form.
        Ok(exe.canonicalize().map_or(exe.clone(), |path| {
            let text = path.display().to_string();
            text.strip_prefix(r"\\?\").map_or(path, Into::into)
        }))
    }

    fn command_key(root: &str) -> String {
        format!(r"{root}\shell\open\command")
    }

    /// Registers the scheme for this executable. `Ok(false)` when it
    /// already was, so nothing changed.
    pub fn claim() -> std::io::Result<bool> {
        let exe = exe()?;
        let current = read(&command_key(SCHEME_KEY), "");
        let up_to_date = handler_for(current.as_deref(), &exe) == Handler::Spotifast
            && read(&command_key(&format!(r"Software\Classes\{PROG_ID}")), "")
                .is_some_and(|command| runs(&command, &exe));
        if up_to_date {
            return Ok(false);
        }
        let command = open_command(&exe);
        let icon = icon(&exe);
        for root in [
            SCHEME_KEY.to_owned(),
            format!(r"Software\Classes\{PROG_ID}"),
        ] {
            write(&root, "", "URL:Spotify link")?;
            write(&root, "URL Protocol", "")?;
            write(&format!(r"{root}\DefaultIcon"), "", &icon)?;
            write(&command_key(&root), "", &command)?;
        }
        write(CAPABILITIES_KEY, "ApplicationName", "Spotifast")?;
        write(
            CAPABILITIES_KEY,
            "ApplicationDescription",
            "A native Spotify client",
        )?;
        write(
            &format!(r"{CAPABILITIES_KEY}\URLAssociations"),
            "spotify",
            PROG_ID,
        )?;
        write(
            r"Software\RegisteredApplications",
            "Spotifast",
            CAPABILITIES_KEY,
        )?;
        notify();
        Ok(true)
    }

    /// Removes the scheme while it names this executable. The candidate
    /// entry in Default apps stays: the installer owns it for installed
    /// copies, and it opens nothing on its own.
    pub fn release() -> std::io::Result<()> {
        let exe = exe()?;
        let current = read(&command_key(SCHEME_KEY), "");
        if handler_for(current.as_deref(), &exe) != Handler::Spotifast {
            return Ok(());
        }
        let key = wide(SCHEME_KEY);
        check(unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key.as_ptr()) })?;
        notify();
        Ok(())
    }

    /// Tells the shell its associations changed, so Explorer and browsers
    /// see the new handler without signing out.
    fn notify() {
        unsafe {
            SHChangeNotify(
                SHCNE_ASSOCCHANGED as i32,
                SHCNF_IDLIST,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn exe() -> PathBuf {
        PathBuf::from(r"C:\Users\me\Apps\Spotifast\spotifast.exe")
    }

    #[test]
    fn the_open_command_quotes_the_executable_and_the_link() {
        // #given / #when / #then
        assert_eq!(
            open_command(&exe()),
            r#""C:\Users\me\Apps\Spotifast\spotifast.exe" "%1""#
        );
        assert_eq!(
            icon(&exe()),
            r#""C:\Users\me\Apps\Spotifast\spotifast.exe",0"#
        );
    }

    #[test]
    fn recognises_its_own_command_in_any_case_or_quoting() {
        // #given / #when / #then
        assert!(runs(&open_command(&exe()), &exe()));
        assert!(runs(
            r#""c:/users/ME/apps/spotifast/SPOTIFAST.EXE" "%1""#,
            &exe()
        ));
        assert!(runs(r"C:\Users\me\Apps\Spotifast\spotifast.exe %1", &exe()));
    }

    #[test]
    fn another_program_or_another_copy_is_not_spotifast() {
        // #given
        let official = r#""C:\Users\me\AppData\Roaming\Spotify\Spotify.exe" --protocol-uri="%1""#;
        let older_copy = r#""C:\Users\me\Desktop\spotifast-old.exe" "%1""#;

        // #when / #then
        assert_eq!(
            handler_for(Some(official), &exe()),
            Handler::Other(official.to_owned())
        );
        assert_eq!(
            handler_for(Some(older_copy), &exe()),
            Handler::Other(older_copy.to_owned())
        );
        assert_eq!(handler_for(None, &exe()), Handler::Nobody);
        assert_eq!(
            handler_for(Some(&open_command(&exe())), &exe()),
            Handler::Spotifast
        );
        assert!(!runs("", &exe()));
    }
}
