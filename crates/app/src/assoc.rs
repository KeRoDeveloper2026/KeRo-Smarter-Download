//! "Make KeRo Smarter Download the main program for torrents"
//! (Options > Torrents): .torrent files and magnet: links of Windows open
//! in KeRo Smarter Download, or no more. The same keys the setup writes,
//! in the user's own part of the registry (no administrator needed), and
//! everything goes through winreg — this module never touches the
//! registry itself.
//!
//! Turning it off removes only what points at this program: the current
//! open commands are read first, and if one of them names a different
//! program — the user has given the association to someone else in the
//! meantime — everything is left exactly as it is.

use std::path::Path;

const CLASSES: &str = r"Software\Classes";
const PROG_ID: &str = "KeRoDownload.torrent";
const PROG_NAME: &str = "KeRo Smarter Download torrent file";

fn prog_id_key() -> String {
    format!(r"{CLASSES}\{PROG_ID}")
}

fn torrent_key() -> String {
    format!(r"{CLASSES}\.torrent")
}

/// The key whose (default) value starts a program for `what`: our ProgID
/// ("KeRoDownload.torrent") or a scheme ("magnet").
fn command_key(what: &str) -> String {
    format!(r"{CLASSES}\{what}\shell\open\command")
}

/// The value of a shell\open\command key that starts this program with
/// the file (or link) Windows hands it: `"<exe>" "%1"`. The quotes keep a
/// path with spaces in it one piece.
fn open_command(exe: &Path) -> String {
    format!("\"{}\" \"%1\"", exe.display())
}

/// Make KeRo Smarter Download the program for .torrent files and
/// magnet: links (`on` = true), or give that up again (`on` = false).
/// See the module text for what "give up" does and does not remove.
pub fn set_torrent_default(on: bool, exe: &Path) -> anyhow::Result<()> {
    if on {
        crate::winreg::set_string(&torrent_key(), "", PROG_ID)?;
        crate::winreg::set_string(&prog_id_key(), "", PROG_NAME)?;
        let cmd = open_command(exe);
        crate::winreg::set_string(&command_key(PROG_ID), "", &cmd)?;
        crate::winreg::set_string(&command_key("magnet"), "", &cmd)?;
        Ok(())
    } else {
        remove_torrent_default(exe)
    }
}

fn remove_torrent_default(exe: &Path) -> anyhow::Result<()> {
    let ours = open_command(exe);
    // If a command that is there now is not the one we write, another
    // program owns that side of the association: leave everything alone.
    for key in [command_key(PROG_ID), command_key("magnet")] {
        if let Some(current) = crate::winreg::get_string(&key, "")? {
            if !current.eq_ignore_ascii_case(&ours) {
                return Ok(());
            }
        }
    }
    // Our ProgID is wholly ours: the whole tree goes.
    crate::winreg::delete_tree(&prog_id_key())?;
    // The .torrent pointer is ours only while it names our ProgID.
    if crate::winreg::get_string(&torrent_key(), "")?.as_deref() == Some(PROG_ID) {
        crate::winreg::delete_tree(&torrent_key())?;
    }
    // The magnet command key holds nothing but the command we wrote.
    crate::winreg::delete_tree(&command_key("magnet"))?;
    Ok(())
}

/// Is KeRo Smarter Download (this `exe`) the program Windows opens
/// .torrent files with right now?
pub fn is_torrent_default(exe: &Path) -> bool {
    let pointed = crate::winreg::get_string(&torrent_key(), "")
        .ok()
        .flatten()
        .as_deref()
        == Some(PROG_ID);
    if !pointed {
        return false;
    }
    crate::winreg::get_string(&command_key(PROG_ID), "")
        .ok()
        .flatten()
        .map(|c| c.eq_ignore_ascii_case(&open_command(exe)))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_command_quotes_a_path_with_spaces() {
        let exe = Path::new(r"C:\Program Files\KeRo\KeRoDownload.exe");
        assert_eq!(
            open_command(exe),
            r#""C:\Program Files\KeRo\KeRoDownload.exe" "%1""#
        );
    }

    #[test]
    fn open_command_quotes_a_plain_path_too() {
        let exe = Path::new(r"C:\KeRo\KeRoDownload.exe");
        assert_eq!(open_command(exe), r#""C:\KeRo\KeRoDownload.exe" "%1""#);
    }

    #[test]
    fn keys_are_where_windows_expects_them() {
        assert_eq!(prog_id_key(), r"Software\Classes\KeRoDownload.torrent");
        assert_eq!(torrent_key(), r"Software\Classes\.torrent");
        assert_eq!(
            command_key(PROG_ID),
            r"Software\Classes\KeRoDownload.torrent\shell\open\command"
        );
        assert_eq!(
            command_key("magnet"),
            r"Software\Classes\magnet\shell\open\command"
        );
    }

    #[test]
    fn not_the_default_without_a_registry() {
        // Off Windows (and before anything was ever written) the answer
        // is simply no.
        assert!(!is_torrent_default(Path::new("KeRoDownload.exe")));
    }
}
