use thiserror::Error;

/// Messages can go straight into a setup alert. Neither paths nor file contents are
/// included, even when an error comes from the filesystem or an archive parser.
#[derive(Debug, Clone, Copy, Error, Eq, PartialEq)]
#[non_exhaustive]
pub enum SetupError {
    #[error(
        "Your saved player names could not be read. You can still use this window with temporary names."
    )]
    Preferences,
    #[error("Close the other Smash Couch window, then open this one again.")]
    Busy,
    #[error(
        "Smash Couch couldn’t open its own folder. Check that you can save files on this Mac and that the folder isn’t a shortcut."
    )]
    Profile,
    #[error(
        "The saved settings changed. Close any other player and reopen Smash Couch. Your settings were left alone."
    )]
    Settings,
    #[error(
        "Smash Couch couldn’t finish restoring your setup. Keep your files in place and ask for help before trying again."
    )]
    Recovery,
    #[error(
        "Smash Couch couldn’t save the files. Check free space and allow access when your Mac asks, then try again."
    )]
    Storage,
    #[error(
        "Choose the full game ending in .xci or .nsp. Use the original file on a connected drive. An update, shortcut or ZIP won’t work."
    )]
    Game,
    #[error(
        "Choose the original file named prod.keys from your Switch. This copy is missing, unreadable or incomplete."
    )]
    Keys,
    #[error(
        "Choose your original Switch firmware ZIP and leave it zipped. The game and app downloads won’t work here."
    )]
    Firmware,
    #[error(
        "That ZIP is too large or has too many items. Choose the ZIP with only your Switch system software."
    )]
    FirmwareSize,
    #[error(
        "This build doesn’t include a verified Rust player. You can finish setup now and play later with a build that includes the player."
    )]
    PlayerMissing,
    #[error(
        "The player is missing files or has changed. Keep your game and saves. Get a fresh copy of Smash Couch and open it from Applications."
    )]
    PlayerChanged,
    #[error(
        "Your Mac couldn’t verify the player. Get a fresh copy of Smash Couch before starting a game."
    )]
    Signature,
}
pub type Result<T> = std::result::Result<T, SetupError>;

impl From<std::io::Error> for SetupError {
    fn from(_: std::io::Error) -> Self {
        Self::Storage
    }
}
