use crate::paths;
use std::fmt::Debug;
use std::fs;
use std::path::{Path, PathBuf};

use crate::pure::profiles::{EdpPolicy, GpuPref, MonitorSnapshot, render_profile_lua};
use crate::sysio::profiles::{
    ProfileDirs, active_profile_name, is_rendered, load_profiles, monitor_signature,
    monitor_snapshot_all, render_to_dir, repoint_active_profile,
};
use monitor_profiles::to_toml;

pub struct SaveOpts {
    pub edp: EdpPolicy,
    pub gpu: GpuPref,
    pub priority: Option<i64>,
    pub force: bool,
    pub dry_run: bool,
}

fn difference<T: PartialEq + Debug>(
    differences: &mut Vec<String>,
    label: &str,
    field: &str,
    legacy: &T,
    toml: &T,
) {
    if legacy != toml {
        differences.push(format!("{label}: {field} legacy={legacy:?} toml={toml:?}"));
    }
}

pub fn verify_profiles(
    legacy: &monitor_profiles::Profile,
    toml: &monitor_profiles::Profile,
    connected: Option<&[monitor_profiles::ConnectedOutput]>,
) -> Vec<String> {
    let mut differences = Vec::new();
    let label = legacy.name.as_str();
    difference(
        &mut differences,
        label,
        "matches",
        &legacy.matches,
        &toml.matches,
    );
    difference(&mut differences, label, "edp", &legacy.edp, &toml.edp);
    difference(&mut differences, label, "gpu", &legacy.gpu, &toml.gpu);
    difference(
        &mut differences,
        label,
        "priority",
        &legacy.priority,
        &toml.priority,
    );
    difference(&mut differences, label, "hooks", &legacy.hooks, &toml.hooks);
    difference(
        &mut differences,
        label,
        "workspaces",
        &legacy.workspaces,
        &toml.workspaces,
    );
    compare_layouts(
        &mut differences,
        label,
        &monitor_profiles::resolve_all(legacy),
        &monitor_profiles::resolve_all(toml),
    );
    if let Some(connected) = connected {
        compare_layouts(
            &mut differences,
            label,
            &monitor_profiles::resolve(legacy, connected),
            &monitor_profiles::resolve(toml, connected),
        );
    }
    differences
}

fn compare_layouts(
    differences: &mut Vec<String>,
    profile_name: &str,
    legacy: &monitor_profiles::ResolvedLayout,
    toml: &monitor_profiles::ResolvedLayout,
) {
    difference(
        differences,
        profile_name,
        "output-count",
        &legacy.outputs.len(),
        &toml.outputs.len(),
    );
    for (a, b) in legacy.outputs.iter().zip(&toml.outputs) {
        let label = format!("{profile_name}.{}", a.selector);
        difference(differences, &label, "selector", &a.selector, &b.selector);
        difference(differences, &label, "mode", &a.mode, &b.mode);
        difference(differences, &label, "position", &a.position, &b.position);
        difference(differences, &label, "scale", &a.scale, &b.scale);
        difference(differences, &label, "transform", &a.transform, &b.transform);
        difference(differences, &label, "enabled", &a.enabled, &b.enabled);
    }
}

fn legacy_files(dir: &Path, only: Option<&str>) -> Vec<PathBuf> {
    let mut files = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let extension = path.extension().and_then(|x| x.to_str());
            let name = path.file_name().and_then(|x| x.to_str()).unwrap_or("");
            matches!(extension, Some("conf" | "lua"))
                && !name.starts_with('.')
                && !name.starts_with(".active.")
                && only.is_none_or(|wanted| path.file_stem().is_some_and(|x| x == wanted))
        })
        .collect::<Vec<_>>();
    files.sort();
    files.dedup_by(|a, b| {
        if a.file_stem() == b.file_stem() {
            if a.extension().and_then(|x| x.to_str()) == Some("lua") {
                *b = a.clone();
            }
            true
        } else {
            false
        }
    });
    files
}

#[derive(Default)]
struct LiveMonitors {
    connected: Vec<monitor_profiles::ConnectedOutput>,
    signature: Vec<String>,
}

impl LiveMonitors {
    fn query() -> Self {
        Self {
            connected: monitor_snapshot_all()
                .into_iter()
                .map(|m| monitor_profiles::ConnectedOutput {
                    name: m.name,
                    description: m.description,
                })
                .collect(),
            signature: monitor_signature(),
        }
    }
}

fn verify_dirs(
    dirs: &ProfileDirs,
    only: Option<&str>,
    monitors: &LiveMonitors,
) -> (usize, Vec<String>) {
    let mut count = 0;
    let mut differences = Vec::new();
    for legacy_path in legacy_files(&dirs.user, only) {
        let name = legacy_path.file_stem().unwrap().to_string_lossy();
        let Some(toml_path) = dirs.existing(&name) else {
            continue;
        };
        if is_rendered(&legacy_path) {
            continue;
        }
        let Ok(legacy_text) = fs::read_to_string(&legacy_path) else {
            differences.push(format!("{name}: cannot read legacy file"));
            continue;
        };
        let Ok(toml_text) = fs::read_to_string(&toml_path) else {
            differences.push(format!("{name}: cannot read TOML file"));
            continue;
        };
        let Ok((a, _)) = monitor_profiles::legacy::to_profile(&name, &legacy_text) else {
            differences.push(format!("{name}: cannot parse legacy file"));
            continue;
        };
        let Ok((b, _)) = monitor_profiles::from_toml(&name, &toml_text) else {
            differences.push(format!("{name}: cannot parse TOML file"));
            continue;
        };
        let live = b
            .matches
            .iter()
            .all(|m| monitor_profiles::match_in_signature(m, &monitors.signature))
            .then_some(monitors.connected.as_slice());
        if a.monitors.is_empty() && b.monitors.is_empty() {
            differences.push(format!(
                "{name}: resolves to zero monitors on both sides — the layout was \
                 not preserved (an empty-vs-empty comparison is not a match)"
            ));
            continue;
        }
        differences.extend(verify_profiles(&a, &b, live));
        count += 1;
    }
    (count, differences)
}

fn warn_if_user_only(dirs: &ProfileDirs) {
    if !dirs.shared_writable {
        eprintln!(
            "NOTE the login screen will not see this: it reads only {}, and you cannot write \
             there. Membership in the monitor-profiles group gives access.",
            dirs.shared.display()
        );
    }
}

fn store_profile(dirs: &ProfileDirs, name: &str, toml: &str) -> std::io::Result<PathBuf> {
    let stored = dirs.store(name, toml)?;
    if let Some(removed) = stored.removed_user_copy {
        println!(
            "removed {} so that it does not hide the shared profile",
            removed.display()
        );
    }
    Ok(stored.path)
}

fn save_profile(
    dirs: &ProfileDirs,
    name: &str,
    opts: &SaveOpts,
    monitors: &[MonitorSnapshot],
) -> i32 {
    if let Some(existing) = dirs.existing(name)
        && !opts.force
    {
        eprintln!(
            "profile {name} already exists at {}. Use --force to overwrite it.",
            existing.display()
        );
        return 1;
    }
    let date = jiff::Zoned::now().strftime("%Y-%m-%d").to_string();
    let (text, warnings) =
        match render_profile_lua(name, &date, monitors, opts.edp, opts.gpu, opts.priority) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("capture failed: {e}");
                return 1;
            }
        };
    for w in warnings {
        eprintln!("WARNING {w}");
    }
    let (profile, migration_warnings) = match monitor_profiles::legacy::to_profile(name, &text) {
        Ok(result) => result,
        Err(e) => {
            eprintln!("captured profile could not be converted: {e}");
            return 1;
        }
    };
    for warning in migration_warnings {
        eprintln!("WARNING {warning}");
    }
    let target = match store_profile(dirs, name, &to_toml(&profile)) {
        Ok(path) => path,
        Err(e) => {
            eprintln!("write failed: {e}");
            return 1;
        }
    };
    if let Err(e) = render_to_dir(&dirs.user, &profile) {
        eprintln!("render write failed: {e}");
        return 1;
    }
    println!("saved {}", target.display());
    warn_if_user_only(dirs);
    for matched in &profile.matches {
        println!("  match = {matched}");
    }
    println!(
        "the daemon auto-selects by signature on the next monitor change; \
         `hyprstate profile switch {name}` applies it now"
    );
    0
}

fn migrate_profiles(
    dirs: &ProfileDirs,
    only: Option<&str>,
    opts: &SaveOpts,
    monitors: &LiveMonitors,
) -> i32 {
    let mut converted = 0;
    for legacy_path in legacy_files(&dirs.user, only) {
        let stem = legacy_path.file_stem().unwrap().to_string_lossy();
        if let Some(existing) = dirs.existing(&stem)
            && !opts.force
        {
            println!("skipping {} (TOML exists)", existing.display());
            continue;
        }
        if is_rendered(&legacy_path) {
            println!(
                "skipping {} (rendered from a TOML profile, not a legacy source)",
                legacy_path.display()
            );
            continue;
        }
        let target = dirs.target(&stem);
        let text = match fs::read_to_string(&legacy_path) {
            Ok(text) => text,
            Err(e) => {
                eprintln!("{}: {e}", legacy_path.display());
                return 1;
            }
        };
        let (profile, warnings) = match monitor_profiles::legacy::to_profile(&stem, &text) {
            Ok(result) => result,
            Err(e) => {
                eprintln!("{}: {e}", legacy_path.display());
                return 1;
            }
        };
        for warning in warnings {
            eprintln!("WARNING {}: {warning}", legacy_path.display());
        }
        if profile.monitors.is_empty() {
            eprintln!(
                "{}: converts to zero monitors, so {} was not written. \
                 Convert this profile by hand.",
                legacy_path.display(),
                target.display()
            );
            return 1;
        }
        if opts.dry_run {
            println!("would write {}", target.display());
        } else {
            match store_profile(dirs, &stem, &to_toml(&profile)) {
                Ok(path) => println!("wrote {}", path.display()),
                Err(e) => {
                    eprintln!("{}: {e}", target.display());
                    return 1;
                }
            }
        }
        converted += 1;
    }
    if converted > 0 {
        warn_if_user_only(dirs);
    }
    if opts.dry_run {
        println!("{converted} profiles would be migrated");
        return 0;
    }
    let (count, differences) = verify_dirs(dirs, only, monitors);
    if !differences.is_empty() {
        for difference in differences {
            eprintln!("{difference}");
        }
        return 1;
    }
    println!("{count} profiles verified identical");
    0
}

pub fn run(action: &str, name: Option<&str>, save: &SaveOpts) -> i32 {
    let needs_live = matches!(action, "list" | "current" | "switch" | "save");
    let profiles = if needs_live {
        load_profiles()
    } else {
        Vec::new()
    };
    let signature = if needs_live {
        monitor_signature()
    } else {
        Vec::new()
    };

    match action {
        "save" => {
            let Some(name) = name else {
                eprintln!("save requires a profile name");
                return 2;
            };
            let valid = !name.is_empty()
                && !name.starts_with('.')
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
            if !valid {
                eprintln!("profile names are [A-Za-z0-9._-]+ and must not start with '.'");
                return 2;
            }
            save_profile(
                &ProfileDirs::from_env(),
                name,
                save,
                &monitor_snapshot_all(),
            )
        }
        "list" => {
            let mut sorted = profiles;
            sorted.sort_by_key(|p| std::cmp::Reverse(p.priority));
            for p in &sorted {
                let applies = if p
                    .matches
                    .iter()
                    .all(|m| monitor_profiles::match_in_signature(m, &signature))
                {
                    "✓"
                } else {
                    " "
                };
                println!(
                    "  [{applies}] {:<28} prio={} edp={:<7} match=[{}]",
                    p.name,
                    p.priority,
                    p.edp.as_str(),
                    p.matches.join(", ")
                );
            }
            0
        }
        "current" => {
            match active_profile_name() {
                Some(name) => println!("{name}"),
                None => println!("(no active profile)"),
            }
            0
        }
        "switch" => {
            let Some(name) = name else {
                eprintln!("switch requires a profile name");
                return 2;
            };
            let Some(profile) = profiles.iter().find(|p| p.name == name) else {
                eprintln!("unknown profile: {name}");
                eprintln!(
                    "available: {}",
                    profiles
                        .iter()
                        .map(|p| p.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                return 1;
            };
            let target = paths::profiles_dir().join(format!("{}.lua", profile.name));
            if let Err(e) = repoint_active_profile(&target) {
                eprintln!("symlink failed: {e}");
                return 1;
            }
            let _ = std::process::Command::new("hyprctl").arg("reload").status();
            println!("switched to {name}");
            0
        }
        "migrate" => migrate_profiles(&ProfileDirs::from_env(), name, save, &LiveMonitors::query()),
        "verify" => {
            let (count, differences) =
                verify_dirs(&ProfileDirs::from_env(), name, &LiveMonitors::query());
            if differences.is_empty() {
                println!("{count} profiles verified identical");
                0
            } else {
                for difference in differences {
                    eprintln!("{difference}");
                }
                1
            }
        }
        other => {
            eprintln!("unknown action: {other}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sysio::profiles::load_profiles_merged;
    use monitor_profiles::{Mode, Monitor, Profile};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn lua_twin_displaces_conf_for_migration() {
        let dir = std::env::temp_dir().join(format!("hyprstate-legacy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for name in ["desk.conf", "desk.lua", "solo.conf"] {
            fs::write(dir.join(name), "").unwrap();
        }
        let picked = legacy_files(&dir, None);
        let names = picked
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(names, vec!["desk.lua", "solo.conf"]);
    }

    fn profile(monitors: Vec<Monitor>) -> Profile {
        Profile {
            name: "test".into(),
            description: String::new(),
            matches: vec!["Panel".into()],
            edp: EdpPolicy::Auto,
            gpu: GpuPref::Auto,
            hooks: vec![],
            priority: 1,
            monitors,
            workspaces: vec![],
        }
    }

    fn monitor(output: &str, scale: f64, position: Option<(i32, i32)>) -> Monitor {
        Monitor {
            output: output.into(),
            mode: Mode::parse("3840x2160@60"),
            scale,
            position,
            transform: 0,
            enabled: true,
        }
    }

    #[test]
    fn verify_detects_scale_drift() {
        let a = profile(vec![monitor("DP-1", 1.5, Some((0, 0)))]);
        let b = profile(vec![monitor("DP-1", 1.6, Some((0, 0)))]);
        let differences = verify_profiles(&a, &b, None);
        assert_eq!(differences.len(), 1);
        assert!(differences[0].contains(": scale "));
    }

    #[test]
    fn verify_accepts_identical() {
        let a = profile(vec![monitor("DP-1", 1.5, Some((0, 0)))]);
        assert!(verify_profiles(&a, &a, None).is_empty());
    }

    #[test]
    fn verify_catches_position_source_difference() {
        let a = profile(vec![
            monitor("DP-1", 1.5, Some((0, 0))),
            monitor("DP-2", 1.5, Some((0, 0))),
        ]);
        let b = profile(vec![monitor("DP-1", 1.5, None), monitor("DP-2", 1.5, None)]);
        let differences = verify_profiles(&a, &b, None);
        assert!(differences.iter().any(|d| d.contains("position")));
    }

    fn round_trip(text: &str, name: &str) -> (Profile, Profile) {
        let (legacy, warnings) = monitor_profiles::legacy::to_profile(name, text).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let serialized = to_toml(&legacy);
        let (toml, warnings) = monitor_profiles::from_toml(name, &serialized).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(verify_profiles(&legacy, &toml, None).is_empty());
        (legacy, toml)
    }

    #[test]
    fn round_trip_laptop_only() {
        let (_, profile) = round_trip(
            include_str!("../../tests/fixtures/laptop-only.conf"),
            "laptop-only",
        );
        let output = &monitor_profiles::resolve_all(&profile).outputs[0];
        assert_eq!(output.selector, "eDP-2");
        assert_eq!(output.position, (0, 0));
        assert_eq!(output.scale, 1.25);
    }

    #[test]
    fn round_trip_dual_4k() {
        let (_, profile) = round_trip(include_str!("../../tests/fixtures/dual-4k.lua"), "dual-4k");
        let layout = monitor_profiles::resolve_all(&profile);
        assert_eq!(
            layout
                .outputs
                .iter()
                .map(|o| o.position.0)
                .collect::<Vec<_>>(),
            vec![0, 2560, 5120]
        );
        assert_eq!(
            layout.outputs.iter().map(|o| o.scale).collect::<Vec<_>>(),
            vec![1.5, 1.5, 1.6]
        );
    }

    struct TempDirs {
        base: PathBuf,
        dirs: ProfileDirs,
    }

    impl TempDirs {
        fn new(tag: &str, shared_writable: bool) -> Self {
            let base = std::env::temp_dir().join(format!("hyprstate-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            let dirs = ProfileDirs {
                user: base.join("user"),
                shared: base.join("shared"),
                shared_writable,
            };
            fs::create_dir_all(&dirs.user).unwrap();
            fs::create_dir_all(&dirs.shared).unwrap();
            Self { base, dirs }
        }

        fn user(&self, file: &str) -> PathBuf {
            self.dirs.user.join(file)
        }

        fn shared(&self, file: &str) -> PathBuf {
            self.dirs.shared.join(file)
        }

        fn effective_scale(&self, name: &str) -> f64 {
            load_profiles_merged(&self.dirs.user, &self.dirs.shared)
                .iter()
                .find(|p| p.name == name)
                .unwrap()
                .monitors[0]
                .scale
        }
    }

    impl Drop for TempDirs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    const OLD_TOML: &str = "match = [\"Panel\"]\n\n[[monitor]]\noutput = \"desc:Panel\"\nmode = \"1920x1080@60\"\nscale = 1.0\n";
    const LEGACY_CONF: &str = "#@ match = Panel\nmonitor = desc:Panel,1920x1080@60,0x0,2\n";

    fn opts(force: bool) -> SaveOpts {
        SaveOpts {
            edp: EdpPolicy::Auto,
            gpu: GpuPref::Auto,
            priority: None,
            force,
            dry_run: false,
        }
    }

    fn save_desk(t: &TempDirs, force: bool) -> i32 {
        let live = MonitorSnapshot {
            name: "DP-1".into(),
            description: "Panel".into(),
            width: 1920,
            height: 1080,
            refresh: 60.0,
            x: 0,
            y: 0,
            scale: 2.0,
            transform: 0,
            disabled: false,
        };
        save_profile(&t.dirs, "desk", &opts(force), &[live])
    }

    fn migrate_desk(t: &TempDirs, force: bool) -> i32 {
        fs::write(t.user("desk.conf"), LEGACY_CONF).unwrap();
        migrate_profiles(&t.dirs, None, &opts(force), &LiveMonitors::default())
    }

    type Action = fn(&TempDirs, bool) -> i32;
    const ACTIONS: [(&str, Action); 2] = [("save", save_desk), ("migrate", migrate_desk)];

    #[test]
    fn writes_to_the_shared_folder_when_writable() {
        for (action, act) in ACTIONS {
            let t = TempDirs::new(&format!("{action}-shared"), true);
            assert_eq!(act(&t, false), 0, "{action}");
            assert!(t.shared("desk.toml").exists(), "{action}");
            assert!(!t.user("desk.toml").exists(), "{action}");
            let mode = fs::metadata(t.shared("desk.toml"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o664, "{action}");
            assert_eq!(t.effective_scale("desk"), 2.0, "{action}");
            assert!(t.user("desk.lua").exists(), "{action}");
            assert!(!t.shared("desk.lua").exists(), "{action}");
        }
    }

    #[test]
    fn writes_to_the_user_folder_without_shared_access() {
        for (action, act) in ACTIONS {
            let t = TempDirs::new(&format!("{action}-user"), false);
            assert_eq!(act(&t, false), 0, "{action}");
            assert!(t.user("desk.toml").exists(), "{action}");
            assert_eq!(fs::read_dir(&t.dirs.shared).unwrap().count(), 0, "{action}");
            assert_eq!(t.effective_scale("desk"), 2.0, "{action}");
        }
    }

    #[test]
    fn a_profile_in_either_folder_needs_force() {
        for (action, act) in ACTIONS {
            for in_shared in [true, false] {
                for writable in [true, false] {
                    let t = TempDirs::new(&format!("{action}-protect"), writable);
                    let (kept, absent) = if in_shared {
                        (t.shared("desk.toml"), t.user("desk.toml"))
                    } else {
                        (t.user("desk.toml"), t.shared("desk.toml"))
                    };
                    fs::write(&kept, OLD_TOML).unwrap();
                    act(&t, false);
                    assert_eq!(fs::read_to_string(&kept).unwrap(), OLD_TOML, "{action}");
                    assert!(!absent.exists(), "{action}");
                }
            }
        }
    }

    #[test]
    fn save_reports_failure_when_the_name_is_taken() {
        let t = TempDirs::new("save-taken", true);
        fs::write(t.shared("desk.toml"), OLD_TOML).unwrap();
        assert_eq!(save_desk(&t, false), 1);
    }

    #[test]
    fn force_replaces_the_shared_profile_and_removes_the_user_copy() {
        for (action, act) in ACTIONS {
            let t = TempDirs::new(&format!("{action}-force"), true);
            fs::write(t.user("desk.toml"), OLD_TOML).unwrap();
            fs::write(t.shared("desk.toml"), OLD_TOML).unwrap();
            assert_eq!(act(&t, true), 0, "{action}");
            assert!(!t.user("desk.toml").exists(), "{action}");
            assert_eq!(t.effective_scale("desk"), 2.0, "{action}");
        }
    }

    #[test]
    fn force_without_shared_access_overrides_in_the_user_folder() {
        for (action, act) in ACTIONS {
            let t = TempDirs::new(&format!("{action}-override"), false);
            fs::write(t.shared("desk.toml"), OLD_TOML).unwrap();
            assert_eq!(act(&t, true), 0, "{action}");
            assert_eq!(
                fs::read_to_string(t.shared("desk.toml")).unwrap(),
                OLD_TOML,
                "{action}"
            );
            assert_eq!(t.effective_scale("desk"), 2.0, "{action}");
        }
    }

    #[test]
    fn force_keeps_a_user_folder_that_links_to_the_shared_one() {
        let t = TempDirs::new("linked", true);
        fs::remove_dir(&t.dirs.user).unwrap();
        std::os::unix::fs::symlink(&t.dirs.shared, &t.dirs.user).unwrap();
        fs::write(t.shared("desk.toml"), OLD_TOML).unwrap();
        assert_eq!(save_desk(&t, true), 0);
        assert_eq!(t.effective_scale("desk"), 2.0);
    }

    #[test]
    fn a_planted_link_leaves_its_target_alone() {
        for (action, act) in ACTIONS {
            let t = TempDirs::new(&format!("{action}-planted"), true);
            let private = t.base.join("private");
            fs::write(&private, "precious").unwrap();
            fs::set_permissions(&private, fs::Permissions::from_mode(0o600)).unwrap();
            let planted = t.shared(&format!("desk.toml.tmp-{}", std::process::id()));
            std::os::unix::fs::symlink(&private, planted).unwrap();
            assert_eq!(act(&t, false), 0, "{action}");
            assert_eq!(
                fs::read_to_string(&private).unwrap(),
                "precious",
                "{action}"
            );
            let mode = fs::metadata(&private).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{action}");
            assert!(!t.shared("desk.toml").is_symlink(), "{action}");
        }
    }

    #[test]
    fn migrate_dry_run_changes_nothing() {
        let t = TempDirs::new("dry-run", true);
        fs::write(t.user("desk.conf"), LEGACY_CONF).unwrap();
        fs::write(t.user("desk.toml"), OLD_TOML).unwrap();
        let dry = SaveOpts {
            dry_run: true,
            ..opts(true)
        };
        assert_eq!(
            migrate_profiles(&t.dirs, None, &dry, &LiveMonitors::default()),
            0
        );
        assert_eq!(fs::read_to_string(t.user("desk.toml")).unwrap(), OLD_TOML);
        assert!(!t.shared("desk.toml").exists());
    }

    #[test]
    fn migrate_force_never_reads_a_rendered_file_back() {
        let t = TempDirs::new("rendered", true);
        let source = format!("{OLD_TOML}enabled = false\n");
        fs::write(t.shared("desk.toml"), &source).unwrap();
        load_profiles_merged(&t.dirs.user, &t.dirs.shared);
        assert!(t.user("desk.lua").exists());
        assert_eq!(
            migrate_profiles(&t.dirs, None, &opts(true), &LiveMonitors::default()),
            0
        );
        assert_eq!(fs::read_to_string(t.shared("desk.toml")).unwrap(), source);
    }

    #[test]
    fn verify_compares_with_the_shared_profile() {
        let t = TempDirs::new("verify-shared", true);
        assert_eq!(migrate_desk(&t, false), 0);
        assert_eq!(
            verify_dirs(&t.dirs, None, &LiveMonitors::default()),
            (1, vec![])
        );
        fs::write(t.shared("desk.toml"), OLD_TOML).unwrap();
        assert!(
            !verify_dirs(&t.dirs, None, &LiveMonitors::default())
                .1
                .is_empty()
        );
    }
}
