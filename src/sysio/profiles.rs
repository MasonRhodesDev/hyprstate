use std::ffi::CString;
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::io::{self, Write};
use std::ops::Deref;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::paths;

#[derive(Debug, Clone, PartialEq)]
pub struct TomlProfile {
    pub inner: monitor_profiles::Profile,
}

impl Deref for TomlProfile {
    type Target = monitor_profiles::Profile;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

pub struct ProfileDirs {
    pub user: PathBuf,
    pub shared: PathBuf,
    pub shared_writable: bool,
}

pub struct Stored {
    pub path: PathBuf,
    pub removed_user_copy: Option<PathBuf>,
}

impl ProfileDirs {
    pub fn from_env() -> Self {
        let shared = paths::system_profiles_dir().to_path_buf();
        Self {
            user: paths::profiles_dir(),
            shared_writable: is_writable_dir(&shared),
            shared,
        }
    }

    pub fn existing(&self, name: &str) -> Option<PathBuf> {
        [&self.user, &self.shared]
            .map(|dir| toml_path(dir, name))
            .into_iter()
            .find(|path| path.exists())
    }

    pub fn target(&self, name: &str) -> PathBuf {
        let dir = if self.shared_writable {
            &self.shared
        } else {
            &self.user
        };
        toml_path(dir, name)
    }

    pub fn store(&self, name: &str, toml: &str) -> io::Result<Stored> {
        let path = self.target(name);
        if !self.shared_writable {
            write_if_changed_atomic(&path, toml)?;
            return Ok(Stored {
                path,
                removed_user_copy: None,
            });
        }
        write_atomic(&path, toml, Some(SHARED_PROFILE_MODE))?;
        let user_copy = toml_path(&self.user, name);
        let hides_shared =
            user_copy.exists() && user_copy.canonicalize()? != path.canonicalize()?;
        if hides_shared {
            fs::remove_file(&user_copy).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!(
                        "wrote {}, but {} still hides it and cannot be removed: {e}",
                        path.display(),
                        user_copy.display()
                    ),
                )
            })?;
        }
        Ok(Stored {
            path,
            removed_user_copy: hides_shared.then_some(user_copy),
        })
    }
}

const SHARED_PROFILE_MODE: u32 = 0o664;

fn toml_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.toml"))
}

fn is_writable_dir(dir: &Path) -> bool {
    let Ok(path) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    dir.is_dir() && unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) } == 0
}

pub fn load_profiles() -> Vec<TomlProfile> {
    load_profiles_merged(&paths::profiles_dir(), paths::system_profiles_dir())
}

pub fn profiles_source_fingerprint() -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    let user_dir = paths::profiles_dir();
    for dir in [paths::system_profiles_dir(), user_dir.as_path()] {
        dir.hash(&mut hasher);
        let Ok(rd) = fs::read_dir(dir) else {
            continue;
        };
        let mut entries: Vec<_> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("toml"))
            .collect();
        entries.sort();
        for path in entries {
            path.hash(&mut hasher);
            if let Ok(meta) = fs::metadata(&path) {
                meta.len().hash(&mut hasher);
                if let Ok(modified) = meta.modified() {
                    modified.hash(&mut hasher);
                }
            }
        }
    }
    hasher.finish()
}

pub fn load_profiles_merged(user_dir: &Path, system_dir: &Path) -> Vec<TomlProfile> {
    let mut profiles = load_profiles_from(user_dir);
    if profiles.is_empty() && has_unmigrated_legacy(user_dir, system_dir) {
        eprintln!(
            "WARNING {}: found legacy .conf/.lua profiles but no .toml; \
             run `hyprstate profile migrate` (TOML is the source of truth)",
            user_dir.display()
        );
    }

    let (system, diagnostics) = load_toml_profiles_from(system_dir);
    for diagnostic in diagnostics {
        eprintln!("WARNING {}: {}", diagnostic.source, diagnostic.message);
    }
    for profile in system {
        if profiles.iter().any(|p| p.name == profile.name) {
            continue;
        }
        if let Err(e) = render_to_dir(user_dir, &profile) {
            eprintln!("WARNING rendering {}: {e}", profile.name);
        }
        profiles.push(profile);
    }
    profiles
}

pub fn load_toml_profiles_from(
    dir: &Path,
) -> (Vec<TomlProfile>, Vec<monitor_profiles::Diagnostic>) {
    let (profiles, diagnostics) = monitor_profiles::load_dir(dir);
    (
        profiles
            .into_iter()
            .map(|inner| TomlProfile { inner })
            .collect(),
        diagnostics,
    )
}

fn is_legacy_render(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("conf" | "lua")
    )
}

pub fn load_profiles_from(dir: &Path) -> Vec<TomlProfile> {
    let (toml_profiles, diagnostics) = load_toml_profiles_from(dir);
    for diagnostic in diagnostics {
        eprintln!("WARNING {}: {}", diagnostic.source, diagnostic.message);
    }
    for profile in &toml_profiles {
        if let Err(e) = render_to_dir(dir, profile) {
            eprintln!("WARNING rendering {}: {e}", profile.name);
        }
    }
    toml_profiles
}

pub fn is_rendered(path: &Path) -> bool {
    fs::read_to_string(path).is_ok_and(|text| text.contains("Do not edit"))
}

fn has_unmigrated_legacy(user_dir: &Path, system_dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(user_dir) else {
        return false;
    };
    rd.flatten().any(|e| {
        let p = e.path();
        if !is_legacy_render(&p) {
            return false;
        }
        if p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'))
        {
            return false;
        }
        let migrated = p
            .file_stem()
            .and_then(|n| n.to_str())
            .is_some_and(|name| toml_path(system_dir, name).exists());
        !migrated && !is_rendered(&p)
    })
}

pub fn render_to_dir(dir: &Path, profile: &monitor_profiles::Profile) -> std::io::Result<()> {
    let (content, warnings) = monitor_profiles::render::render_lua(profile);
    for warning in warnings {
        eprintln!("WARNING {}: {warning}", profile.name);
    }
    write_if_changed_atomic(&dir.join(format!("{}.lua", profile.name)), &content)
}

pub fn write_if_changed_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    if fs::read_to_string(path).is_ok_and(|current| current == content) {
        return Ok(());
    }
    write_atomic(path, content, None)
}

fn write_atomic(path: &Path, content: &str, mode: Option<u32>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut tmp = PathBuf::from(path);
    let extension = path.extension().and_then(|x| x.to_str()).unwrap_or("");
    let unpredictable = RandomState::new().hash_one(std::process::id());
    tmp.set_extension(format!("{extension}.tmp-{unpredictable:016x}"));
    let mut file = create_new_file(&tmp)?;
    let written = mode
        .map_or(Ok(()), |mode| {
            file.set_permissions(fs::Permissions::from_mode(mode))
        })
        .and_then(|()| file.write_all(content.as_bytes()))
        .and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

fn create_new_file(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

pub fn select_profile<'a>(
    signature: &[String],
    profiles: &'a [TomlProfile],
) -> Option<&'a TomlProfile> {
    let inner = profiles.iter().map(|p| p.inner.clone()).collect::<Vec<_>>();
    let selected = monitor_profiles::select(signature, &inner)?;
    profiles.iter().find(|p| p.name == selected.name)
}

pub fn active_profile_name() -> Option<String> {
    let link = paths::active_profile_link();
    if !link.is_symlink() {
        return None;
    }
    fs::canonicalize(&link)
        .ok()?
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
}

pub fn repoint_active_profile(target: &Path) -> std::io::Result<()> {
    if target.extension().and_then(|e| e.to_str()) != Some("lua") {
        return Err(std::io::Error::other(format!(
            "profile target is not a .lua render: {}",
            target.display()
        )));
    }
    let link = paths::active_profile_link();
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = link.with_extension("lua.tmp");
    let _ = fs::remove_file(&tmp);
    std::os::unix::fs::symlink(target, &tmp)?;
    fs::rename(&tmp, &link)
}

pub fn monitor_snapshot_all() -> Vec<crate::pure::profiles::MonitorSnapshot> {
    let out = match std::process::Command::new("hyprctl")
        .args(["monitors", "all", "-j"])
        .output()
    {
        Ok(o) => o,
        Err(e) => {
            eprintln!("WARNING hyprctl monitors all failed: {e}");
            return Vec::new();
        }
    };
    let Ok(monitors) = serde_json::from_slice::<Vec<serde_json::Value>>(&out.stdout) else {
        eprintln!("WARNING monitor_snapshot_all: bad hyprctl json");
        return Vec::new();
    };
    monitors
        .iter()
        .map(|m| {
            let s = |k: &str| m.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
            let n = |k: &str| m.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
            crate::pure::profiles::MonitorSnapshot {
                name: s("name"),
                description: s("description"),
                width: n("width") as u32,
                height: n("height") as u32,
                refresh: n("refreshRate"),
                x: n("x") as i32,
                y: n("y") as i32,
                scale: n("scale"),
                transform: n("transform") as u8,
                disabled: m.get("disabled").and_then(|v| v.as_bool()).unwrap_or(false),
            }
        })
        .collect()
}

pub fn monitor_signature() -> Vec<String> {
    let out = match std::process::Command::new("hyprctl")
        .args(["-j", "monitors"])
        .output()
    {
        Ok(o) => o,
        Err(e) => {
            eprintln!("WARNING monitor_signature failed: {e}");
            return Vec::new();
        }
    };
    let Ok(monitors) = serde_json::from_slice::<Vec<serde_json::Value>>(&out.stdout) else {
        eprintln!("WARNING monitor_signature: bad hyprctl json");
        return Vec::new();
    };
    monitors
        .iter()
        .map(|m| {
            m.get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("")
                .to_string()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_profile(dir: &Path, name: &str, output: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join(format!("{name}.toml")),
            format!(
                "match = [\"{output}\"]\n\n[[monitor]]\noutput = \"{output}\"\nmode = \"1920x1080@60\"\n"
            ),
        )
        .unwrap();
    }

    #[test]
    fn system_profiles_merge_and_user_wins_on_name() {
        let base = std::env::temp_dir().join(format!("hyprstate-merge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (user, system) = (base.join("user"), base.join("system"));
        write_profile(&user, "desk", "DP-1");
        write_profile(&system, "desk", "HDMI-A-1");
        write_profile(&system, "shared-only", "DP-9");

        let profiles = load_profiles_merged(&user, &system);
        let mut names: Vec<_> = profiles.iter().map(|p| p.name.clone()).collect();
        names.sort();
        assert_eq!(names, vec!["desk", "shared-only"]);

        let desk = profiles.iter().find(|p| p.name == "desk").unwrap();
        assert_eq!(
            desk.monitors[0].output, "DP-1",
            "the user's profile must win over the system one"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn absent_system_dir_is_harmless() {
        let base = std::env::temp_dir().join(format!("hyprstate-nosys-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let user = base.join("user");
        write_profile(&user, "solo", "DP-1");
        let profiles = load_profiles_merged(&user, &base.join("nonexistent"));
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].name, "solo");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_load_profiles_skips_dotfiles_and_missing_dir() {
        let dir = std::env::temp_dir().join(format!("hyprstate-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(".active.conf"), "#@ match = A\n").unwrap();
        fs::write(dir.join(".active.lua"), "--@ match = A\n").unwrap();
        fs::write(dir.join("good.toml"), "match = [\"A\"]\n").unwrap();
        fs::write(dir.join("bad.toml"), "no_matches_here = true\n").unwrap();
        fs::write(dir.join("notes.txt"), "ignored\n").unwrap();
        let profiles = load_profiles_from(&dir);
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].name, "good");
        assert!(load_profiles_from(&dir.join("nope")).is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_load_profiles_ignores_legacy_only_dir() {
        let dir = std::env::temp_dir().join(format!("hyprstate-test-lua-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("twin.conf"), "#@ match = A\n#@ edp = enable\n").unwrap();
        fs::write(dir.join("twin.lua"), "--@ match = A\n--@ edp = disable\n").unwrap();
        fs::write(dir.join("solo.lua"), "--@ match = B\n").unwrap();
        let profiles = load_profiles_from(&dir);
        assert!(profiles.is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn toml_renders_lua_and_leaves_legacy_conf_alone() {
        let dir = std::env::temp_dir().join(format!("hyprstate-test-toml-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.conf"), "#@ match = legacy\n").unwrap();
        fs::write(dir.join("a.toml"), "match = [\"toml\"]\n").unwrap();
        let profiles = load_profiles_from(&dir);
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].matches, ["toml"]);
        assert!(
            fs::read_to_string(dir.join("a.lua"))
                .unwrap()
                .contains("Do not edit")
        );
        assert_eq!(
            fs::read_to_string(dir.join("a.conf")).unwrap(),
            "#@ match = legacy\n"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn repoint_refuses_non_lua_targets() {
        let err = repoint_active_profile(Path::new("/tmp/whatever.conf")).unwrap_err();
        assert!(err.to_string().contains("not a .lua render"));
    }

    #[test]
    fn empty_toml_set_does_not_load_legacy() {
        let dir =
            std::env::temp_dir().join(format!("hyprstate-test-nolegacy-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.conf"), "#@ match = legacy\n").unwrap();
        let profiles = load_profiles_from(&dir);
        assert!(profiles.is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rendered_file_carries_generated_header() {
        let dir =
            std::env::temp_dir().join(format!("hyprstate-test-header-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.toml"), "match = [\"A\"]\n").unwrap();
        let profiles = load_profiles_from(&dir);
        assert_eq!(profiles.len(), 1);
        let rendered = fs::read_to_string(dir.join("a.lua")).unwrap();
        assert!(rendered.contains("Do not edit"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_folder_is_not_writable() {
        let base = std::env::temp_dir().join(format!("hyprstate-access-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        assert!(!is_writable_dir(&base));
        fs::create_dir_all(&base).unwrap();
        assert!(is_writable_dir(&base));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_legacy_file_with_a_shared_profile_is_migrated() {
        let base = std::env::temp_dir().join(format!("hyprstate-migrated-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (user, system) = (base.join("user"), base.join("system"));
        fs::create_dir_all(&user).unwrap();
        fs::write(user.join("desk.conf"), "#@ match = A\n").unwrap();
        assert!(has_unmigrated_legacy(&user, &system));
        write_profile(&system, "desk", "DP-1");
        assert!(!has_unmigrated_legacy(&user, &system));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_temporary_file_is_never_opened_through_a_link() {
        let base = std::env::temp_dir().join(format!("hyprstate-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        for target in ["present", "absent"] {
            let link = base.join(format!("to-{target}"));
            std::os::unix::fs::symlink(base.join(target), &link).unwrap();
        }
        fs::write(base.join("present"), "precious").unwrap();
        for target in ["present", "absent"] {
            let error = create_new_file(&base.join(format!("to-{target}"))).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        }
        assert_eq!(
            fs::read_to_string(base.join("present")).unwrap(),
            "precious"
        );
        assert!(!base.join("absent").exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_failed_write_leaves_no_temporary_file() {
        let base = std::env::temp_dir().join(format!("hyprstate-failed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let target = base.join("desk.toml");
        fs::create_dir_all(target.join("occupied")).unwrap();
        assert!(write_atomic(&target, "text", None).is_err());
        assert_eq!(fs::read_dir(&base).unwrap().count(), 1);
        fs::remove_dir_all(&base).unwrap();
    }
}
