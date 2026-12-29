use std::path::{Path, PathBuf};
use std::process::Command;

use ksni::blocking::TrayMethods;
use ksni::Tray;

struct ForenTray;

#[derive(Debug, Clone, PartialEq, Eq)]
struct LaunchCommand {
    program: PathBuf,
    args: Vec<String>,
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable_file(candidate))
}

/// Choose how to launch the app. Pure helper so candidate ordering can be
/// tested without spawning processes or mutating process-global env vars.
fn select_launch_command(
    env_launch: Option<&Path>,
    exe: Option<&Path>,
    home: Option<&Path>,
    is_executable: &dyn Fn(&Path) -> bool,
    path_lookup: &dyn Fn(&str) -> Option<PathBuf>,
) -> Option<LaunchCommand> {
    let direct = |program: &Path| LaunchCommand {
        program: program.to_path_buf(),
        args: Vec::new(),
    };

    // (a) Explicit override.
    if let Some(path) = env_launch {
        if is_executable(path) {
            return Some(direct(path));
        }
    }

    // (b) Launch script next to the tray binary, or in a nearby scripts dir
    // (covers both installed and `target/debug` cargo layouts).
    if let Some(exe) = exe {
        if let Some(dir) = exe.parent() {
            let mut candidates = vec![dir.join("foren-launch")];
            if let Some(parent) = dir.parent() {
                candidates.push(parent.join("scripts/foren-launch"));
                if let Some(grandparent) = parent.parent() {
                    candidates.push(grandparent.join("scripts/foren-launch"));
                }
            }
            for candidate in candidates {
                if is_executable(&candidate) {
                    return Some(direct(&candidate));
                }
            }
        }
    }

    // (c) The `foren` binary next to the tray binary or in standard install dirs.
    if let Some(exe) = exe {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("foren");
            if is_executable(&candidate) {
                return Some(direct(&candidate));
            }
        }
    }
    if let Some(home) = home {
        for candidate in [
            home.join(".local/bin/foren"),
            home.join(".local/opt/foren/foren"),
        ] {
            if is_executable(&candidate) {
                return Some(direct(&candidate));
            }
        }
    }

    // (d) Fall back to PATH lookup.
    for name in ["foren-launch", "foren"] {
        if let Some(path) = path_lookup(name) {
            return Some(direct(&path));
        }
    }
    None
}

fn launch_foren() {
    let env_launch = std::env::var_os("FOREN_LAUNCH").map(PathBuf::from);
    let exe = std::env::current_exe().ok();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Some(cmd) = select_launch_command(
        env_launch.as_deref(),
        exe.as_deref(),
        home.as_deref(),
        &is_executable_file,
        &find_on_path,
    ) {
        let _ = Command::new(&cmd.program).args(&cmd.args).spawn();
    }
}

fn make_icon() -> ksni::Icon {
    let size = 64i32;
    let mut data = vec![0u8; (size * size * 4) as usize];
    // Rounded purple tile with a white "F" mark (matches the in-app logo).
    let radius = 14.0f32;
    let half = size as f32 / 2.0;
    let set = |data: &mut Vec<u8>, x: i32, y: i32, rgba: [u8; 4]| {
        if x < 0 || y < 0 || x >= size || y >= size {
            return;
        }
        let idx = ((y * size + x) * 4) as usize;
        // ARGB32 in network byte order: [a, r, g, b]
        data[idx] = rgba[3];
        data[idx + 1] = rgba[0];
        data[idx + 2] = rgba[1];
        data[idx + 3] = rgba[2];
    };
    let in_rounded = |x: f32, y: f32| -> bool {
        let cx = x - half;
        let cy = y - half;
        let r = half - 2.0;
        let qx = cx.abs() - (r - radius);
        let qy = cy.abs() - (r - radius);
        let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
        let inside = qx.max(qy).min(0.0);
        outside + inside - radius <= 0.0
    };
    let fg = [250u8, 250, 252, 255];
    // "F" strokes in normalized tile coords.
    let in_f = |x: f32, y: f32| -> bool {
        let nx = (x - half) / half;
        let ny = (y - half) / half;
        let stem = nx >= -0.30 && nx <= -0.05 && ny >= -0.52 && ny <= 0.52;
        let top = ny >= -0.52 && ny <= -0.30 && nx >= -0.30 && nx <= 0.42;
        let mid = ny >= -0.02 && ny <= 0.18 && nx >= -0.30 && nx <= 0.26;
        stem || top || mid
    };
    for y in 0..size {
        for x in 0..size {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            if in_rounded(fx, fy) {
                if in_f(fx, fy) {
                    set(&mut data, x, y, fg);
                } else {
                    set(&mut data, x, y, [157, 123, 255, 255]);
                }
            }
        }
    }
    ksni::Icon {
        width: size,
        height: size,
        data,
    }
}

impl Tray for ForenTray {
    fn id(&self) -> String {
        "foren-tray".to_string()
    }

    fn title(&self) -> String {
        "Foren".to_string()
    }

    fn icon_name(&self) -> String {
        "foren".to_string()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![make_icon()]
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        launch_foren();
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        vec![
            StandardItem {
                label: "Open Foren".to_string(),
                icon_name: "foren".to_string(),
                activate: Box::new(|_this: &mut Self| launch_foren()),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit tray".to_string(),
                icon_name: "application-exit".to_string(),
                activate: Box::new(|_this: &mut Self| std::process::exit(0)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

fn main() {
    if let Err(err) = ForenTray.spawn() {
        eprintln!("foren-tray: could not connect to the system tray: {err}");
        std::process::exit(1);
    }
    loop {
        std::thread::park();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_executable(paths: &[PathBuf]) -> impl Fn(&Path) -> bool + '_ {
        move |candidate| paths.iter().any(|p| p == candidate)
    }

    #[test]
    fn env_launch_wins_when_executable() {
        let env = PathBuf::from("/custom/foren-launch");
        let candidates = [env.clone()];
        let is_exe = fake_executable(&candidates);
        let exe = PathBuf::from("/opt/foren/foren-tray");
        let cmd = select_launch_command(
            Some(&env),
            Some(&exe),
            None,
            &is_exe,
            &|_| Some(PathBuf::from("/path/foren")),
        )
        .unwrap();
        assert_eq!(cmd.program, env);
        assert!(cmd.args.is_empty());
    }

    #[test]
    fn non_executable_env_launch_falls_through() {
        let env = PathBuf::from("/custom/foren-launch");
        let exe = PathBuf::from("/opt/foren/foren-tray");
        let sibling = PathBuf::from("/opt/foren/foren-launch");
        let candidates = [sibling.clone()];
        let is_exe = fake_executable(&candidates);
        let cmd = select_launch_command(
            Some(&env),
            Some(&exe),
            None,
            &is_exe,
            &|_| None,
        )
        .unwrap();
        assert_eq!(cmd.program, sibling);
    }

    #[test]
    fn launcher_next_to_exe_preferred_over_scripts_and_binary() {
        let exe = PathBuf::from("/opt/foren/foren-tray");
        let sibling = PathBuf::from("/opt/foren/foren-launch");
        let binary = PathBuf::from("/opt/foren/foren");
        let candidates = [sibling.clone(), binary];
        let is_exe = fake_executable(&candidates);
        let cmd = select_launch_command(None, Some(&exe), None, &is_exe, &|_| None).unwrap();
        assert_eq!(cmd.program, sibling);
    }

    #[test]
    fn cargo_target_layout_finds_repo_scripts_launcher() {
        let root = std::env::temp_dir().join(format!(
            "foren-tray-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let debug_dir = root.join("target/debug");
        let scripts_dir = root.join("scripts");
        std::fs::create_dir_all(&debug_dir).unwrap();
        std::fs::create_dir_all(&scripts_dir).unwrap();
        let exe = debug_dir.join("foren-tray");
        std::fs::write(&exe, b"").unwrap();
        let launcher = scripts_dir.join("foren-launch");
        std::fs::write(&launcher, b"#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cmd = select_launch_command(
            None,
            Some(&exe),
            None,
            &is_executable_file,
            &|_| None,
        )
        .unwrap();
        assert_eq!(cmd.program, launcher);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn home_binary_used_before_path_lookup() {
        let home = PathBuf::from("/home/tester");
        let local_bin = home.join(".local/bin/foren");
        let opt = home.join(".local/opt/foren/foren");
        let candidates = [local_bin.clone(), opt];
        let is_exe = fake_executable(&candidates);
        let path = PathBuf::from("/usr/bin/foren");
        let cmd = select_launch_command(
            None,
            None,
            Some(&home),
            &is_exe,
            &|name| if name == "foren" { Some(path.clone()) } else { None },
        )
        .unwrap();
        assert_eq!(cmd.program, local_bin);
    }

    #[test]
    fn path_prefers_foren_launch_then_foren() {
        let launch = PathBuf::from("/usr/local/bin/foren-launch");
        let binary = PathBuf::from("/usr/local/bin/foren");
        let is_exe = fake_executable(&[]);
        let cmd = select_launch_command(
            None,
            None,
            None,
            &is_exe,
            &|name| match name {
                "foren-launch" => Some(launch.clone()),
                "foren" => Some(binary.clone()),
                _ => None,
            },
        )
        .unwrap();
        assert_eq!(cmd.program, launch);

        let cmd = select_launch_command(
            None,
            None,
            None,
            &is_exe,
            &|name| if name == "foren" { Some(binary.clone()) } else { None },
        )
        .unwrap();
        assert_eq!(cmd.program, binary);
    }

    #[test]
    fn no_candidates_returns_none() {
        let is_exe = fake_executable(&[]);
        let cmd = select_launch_command(
            Some(Path::new("/missing")),
            Some(Path::new("/nowhere/foren-tray")),
            Some(Path::new("/nohome")),
            &is_exe,
            &|_| None,
        );
        assert!(cmd.is_none());
    }

    #[test]
    fn executable_check_rejects_non_executable_files() {
        let file = std::env::temp_dir().join(format!(
            "foren-tray-not-exec-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&file, b"").unwrap();
        assert!(!is_executable_file(&file));
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(is_executable_file(&file));
        std::fs::remove_file(&file).unwrap();
    }
}
