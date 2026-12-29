//! The profiles: a file each, listing what it installs and starts.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::Path;

pub const DIR: &str = "/usr/share/native-install/profiles";

/// A compositor started from the login shell on tty1.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Session {
    pub desktop: String,
    pub run: String,
    /// The settings file `config` begins with a copy of.
    #[serde(default)]
    pub config_base: Option<String>,
    /// With init-sv: the compositor's settings file in the user's home, which starts the user's
    /// services, and what goes in it. A script is there with every init, and can be run.
    pub config: Option<(String, String)>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    /// The file's name, without .toml: what install.toml calls it.
    #[serde(skip)]
    pub id: String,
    pub name: String,
    pub description: String,
    pub packages: Vec<String>,
    /// Add the processor's microcode package.
    #[serde(default)]
    pub microcode: bool,
    #[serde(default)]
    pub services: Vec<String>,
    /// Services of Base that this profile has its own for: they stay off.
    #[serde(default)]
    pub replaces: Vec<String>,
    /// It only works with systemd as the init.
    #[serde(default)]
    pub systemd: bool,
    /// native-install doesn't set it up with systemd as the init.
    #[serde(default)]
    pub not_systemd: bool,
    /// It asks logind: elogind takes session-daemon's place where the init isn't systemd.
    #[serde(default)]
    pub logind: bool,
    /// Its compositor opens the screen through libseat, which has a build for each logind.
    #[serde(default)]
    pub libseat: bool,
    /// Files it needs besides its packages' own.
    #[serde(default)]
    pub files: std::collections::BTreeMap<String, String>,
    pub session: Option<Session>,
    /// With init-sv: each user's own services, as in their service files.
    #[serde(default)]
    pub user_services: std::collections::BTreeMap<String, toml::Table>,
}

/// Every profile in `dir`, Base first and Other last. All but Base add to it.
pub fn load(dir: &Path) -> Result<Vec<Profile>> {
    let mut out = vec![];
    for e in std::fs::read_dir(dir).with_context(|| format!("reading the profiles in {}", dir.display()))? {
        let path = e?.path();
        if path.extension().is_none_or(|x| x != "toml") {
            continue;
        }
        let text = std::fs::read_to_string(&path)?;
        let mut p: Profile = toml::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
        p.id = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        out.push(p);
    }
    const ORDER: [&str; 17] = [
        "base", "native-desktop", "plasma", "gnome", "xfce", "cosmic", "cinnamon", "mate", "budgie", "lxqt", "pantheon", "phosh", "sway", "hyprland", "niri", "labwc", "wayfire",
    ];
    out.sort_by_key(|p| (ORDER.iter().position(|o| *o == p.id).unwrap_or(ORDER.len()), p.name.clone()));
    if out.first().is_none_or(|p| p.id != "base") {
        anyhow::bail!("{} has no base.toml", dir.display());
    }
    out.push(Profile {
        id: "other".into(),
        name: "Other".into(),
        description: "Base, plus the packages you name".into(),
        packages: vec![],
        microcode: false,
        services: vec![],
        replaces: vec![],
        systemd: false,
        not_systemd: false,
        logind: false,
        libseat: false,
        files: Default::default(),
        session: None,
        user_services: Default::default(),
    });
    Ok(out)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn all() -> Vec<Profile> {
        load(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../profiles"))).unwrap()
    }

    #[test]
    fn shipped_profiles_read() {
        let ids: Vec<String> = all().into_iter().map(|p| p.id).collect();
        assert_eq!(ids, [
            "base", "native-desktop", "plasma", "gnome", "xfce", "cosmic", "cinnamon", "mate", "budgie", "lxqt", "pantheon", "phosh", "sway", "hyprland", "niri", "labwc", "wayfire", "river", "other"
        ]);
    }
}
