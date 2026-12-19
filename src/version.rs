//! The build label: the version a build names itself by in the window's
//! About page, the crash log and a problem report, so a report says
//! exactly which build it came from.

/// The beta number: raised by one for each beta released. The label is then
/// `<version>-beta.<BETA>`.
pub const BETA: u32 = 2;

/// The build label: the crate's version, plus `-beta.N` in a build with
/// the window. A build of the command-line program alone has the plain
/// version.
pub fn label() -> String {
    if cfg!(feature = "gui") {
        return format!("{}-beta.{BETA}", env!("CARGO_PKG_VERSION"));
    }
    env!("CARGO_PKG_VERSION").to_string()
}

/// The kind of build, in words.
pub fn tier() -> &'static str {
    if cfg!(feature = "gui") {
        return "beta build";
    }
    "command-line build"
}

/// What the build can do in the game, in words.
pub fn reach() -> &'static str {
    if cfg!(feature = "actions") {
        "reads the game and can write to it"
    } else if cfg!(feature = "game") {
        "reads the game, cannot write to it"
    } else {
        "network only, no game access"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_label_starts_with_the_version() {
        let label = label();
        assert!(label.starts_with(env!("CARGO_PKG_VERSION")));
        if cfg!(feature = "gui") {
            assert!(label.ends_with(&format!("-beta.{BETA}")));
            assert_eq!(tier(), "beta build");
        } else {
            assert_eq!(label, env!("CARGO_PKG_VERSION"));
            assert_eq!(tier(), "command-line build");
        }
    }
}
