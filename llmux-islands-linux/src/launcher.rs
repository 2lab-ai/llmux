//! Linux project launch. A folder never becomes shell input for a terminal.
//! The explicit copy action is the only path that produces a command string.

use std::{
    env, fmt,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// Neither a project path nor a command belongs in the daemon or view model.
pub enum Prepared {
    Status(&'static str),
    Copy {
        text: String,
        feedback: &'static str,
    },
    Terminal(Command),
}

#[derive(Debug, PartialEq, Eq)]
pub enum LaunchError {
    Unavailable,
    InvalidConfig,
    InvalidRequest,
    MissingProject,
    MissingTool,
    NoTerminal,
}

impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "Connect to a local llmux daemon first.",
            Self::InvalidConfig => "Check LLMUX_CONFIG and refresh your local connection.",
            Self::InvalidRequest => "Choose Claude Code or Codex.",
            Self::MissingProject => "Choose an existing local project folder.",
            Self::MissingTool => "Install the selected app and llmux, then try again.",
            Self::NoTerminal => "No supported terminal found. Copy the command instead.",
        })
    }
}

impl std::error::Error for LaunchError {}

fn executable(path: &Path) -> bool {
    path.is_absolute()
        && path
            .metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(path) = env::var_os("PATH") {
        dirs.extend(env::split_paths(&path).filter(|dir| dir.is_absolute()));
    }
    if let Some(home) = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".npm-global/bin"));
        dirs.push(home.join(".linuxbrew/bin"));
    }
    dirs.extend(
        [
            "/home/linuxbrew/.linuxbrew/bin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
        ]
        .map(PathBuf::from),
    );
    dirs
}

// Use only known argv-based terminal interfaces. Some generic terminal
// wrappers accept a single shell string for -e and cannot preserve argv.
const TERMINALS: &[(&str, &[&str])] = &[
    ("konsole", &["--separate", "--workdir", "-e"]),
    ("gnome-terminal", &["--working-directory", "--"]),
    ("kitty", &["--directory", "--"]),
    ("alacritty", &["--working-directory", "-e"]),
    ("wezterm", &["start", "--cwd", "--"]),
    ("foot", &["--working-directory", "--"]),
    ("xfce4-terminal", &["--working-directory", "--execute"]),
    ("xterm", &["-e"]),
];

/// Discovery and preparation are side-effect free. The controller alone owns
/// the explicit clipboard or launch action and blocks both in headless modes.
pub fn prepare(
    operation: &str,
    client: &str,
    folder: Option<&Path>,
    endpoint: &str,
    online: bool,
) -> Result<Prepared, LaunchError> {
    if !online || crate::desktop::local_control_port(endpoint).is_none() {
        return Err(LaunchError::Unavailable);
    }
    // Only the terminal child changes its working directory. Resolve the CLI
    // override first, relative to the same directory as the private handoff.
    let config = env::var_os("LLMUX_CONFIG")
        .filter(|value| !value.is_empty())
        .map(std::path::absolute)
        .transpose()
        .map_err(|_| LaunchError::InvalidConfig)?;
    if config.as_deref().is_some_and(|path| !path.is_file()) {
        return Err(LaunchError::InvalidConfig);
    }
    let dirs = search_dirs();
    let sibling = crate::desktop::sibling_cli().ok();
    plan(
        operation,
        client,
        folder,
        config.as_deref(),
        &dirs,
        |name| {
            if name == "llmux" {
                // Launch the same binary that authenticated this dashboard.
                return sibling.clone().filter(|path| executable(path));
            }
            dirs.iter()
                .map(|dir| dir.join(name))
                .find(|path| executable(path))
        },
    )
}

fn plan(
    operation: &str,
    client: &str,
    folder: Option<&Path>,
    config: Option<&Path>,
    dirs: &[PathBuf],
    find: impl Fn(&str) -> Option<PathBuf>,
) -> Result<Prepared, LaunchError> {
    let args: &[&str] = match client {
        "claude" => &["run"],
        "codex" => &["run", "--codex"],
        _ => return Err(LaunchError::InvalidRequest),
    };
    let cli = find("llmux");
    let missing = if cli.is_none() {
        "llmux"
    } else if find(client).is_none() {
        if client == "claude" {
            "claude"
        } else {
            "codex"
        }
    } else {
        ""
    };
    let terminal = TERMINALS
        .iter()
        .find_map(|(name, flags)| find(name).map(|path| (path, *flags)));
    if operation == "check" {
        return Ok(Prepared::Status(
            if missing.is_empty() && terminal.is_none() {
                "terminal"
            } else {
                missing
            },
        ));
    }
    if operation == "install" {
        let command = match missing {
            "llmux" => "brew install 2lab-ai/tap/llmux",
            "claude" => "npm install -g @anthropic-ai/claude-code",
            "codex" => "npm install -g @openai/codex",
            _ => return Err(LaunchError::InvalidRequest),
        };
        return Ok(Prepared::Copy {
            text: command.into(),
            feedback: "Install command copied. Run it in a terminal and reopen Islands.",
        });
    }
    let cli = cli
        .filter(|_| missing.is_empty())
        .ok_or(LaunchError::MissingTool)?;
    let folder = folder
        .filter(|path| path.is_absolute() && path.is_dir())
        .ok_or(LaunchError::MissingProject)?;
    if operation == "copy" {
        let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        let assignment = match config {
            Some(path) => format!(
                "LLMUX_CONFIG={} ",
                quote(path.to_str().ok_or(LaunchError::InvalidConfig)?)
            ),
            None => String::new(),
        };
        return Ok(Prepared::Copy {
            text: format!(
                "cd -- {} && {assignment}{} {}",
                quote(folder.to_str().ok_or(LaunchError::MissingProject)?),
                quote(cli.to_str().ok_or(LaunchError::MissingTool)?),
                args.join(" ")
            ),
            feedback: "Command copied.",
        });
    }
    if operation != "launch" {
        return Err(LaunchError::InvalidRequest);
    }
    let (program, flags) = terminal.ok_or(LaunchError::NoTerminal)?;
    let mut command = Command::new(program);
    command.current_dir(folder);
    if let Some((execute, options)) = flags.split_last() {
        if !options.is_empty() {
            command.args(options).arg(folder);
        }
        command.arg(execute);
    }
    // A desktop launcher can have a different PATH than an interactive shell.
    // Retain desktop/session settings only. Never forward proxy or provider keys.
    command.env_clear();
    if let Some(path) = config {
        command.env("LLMUX_CONFIG", path);
    }
    for key in [
        "HOME",
        "USER",
        "LOGNAME",
        "LANG",
        "LANGUAGE",
        "LC_ALL",
        "LC_CTYPE",
        "SHELL",
        "DISPLAY",
        "XAUTHORITY",
        "WAYLAND_DISPLAY",
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_RUNTIME_DIR",
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_TYPE",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_DATA_DIRS",
        "XDG_CACHE_HOME",
        "SSH_AUTH_SOCK",
    ] {
        if let Some(value) = env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .env(
            "PATH",
            env::join_paths(dirs).map_err(|_| LaunchError::MissingTool)?,
        )
        .arg(cli)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(Prepared::Terminal(command))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn available(name: &str) -> Option<PathBuf> {
        Some(Path::new("/opt/test tools").join(name))
    }

    #[test]
    fn explicit_config_stays_bound_to_the_original_directory_for_copy_and_launch() {
        // Isolate the override and fake tools from the parallel test runner.
        if env::var_os("ISLANDS_FAKE_LAUNCH_TEST").is_none() {
            let root = env::temp_dir().join(format!("islands-config-{}", std::process::id()));
            std::fs::create_dir(&root).unwrap();
            let runner = root.join("test-runner");
            std::fs::hard_link(env::current_exe().unwrap(), &runner)
                .or_else(|_| std::fs::copy(env::current_exe().unwrap(), &runner).map(|_| ()))
                .unwrap();
            let result = Command::new(&runner)
                .args(["--exact", "launcher::tests::explicit_config_stays_bound_to_the_original_directory_for_copy_and_launch"])
                .env_clear()
                .current_dir(&root)
                .env("HOME", &root)
                .env("PATH", &root)
                .env("ISLANDS_FAKE_LAUNCH_TEST", &root)
                .env("LLMUX_CONFIG", "./Z's account.json")
                .env("LLMUX_URL", "https://wrong.invalid")
                .env("LLMUX_API_KEY", "test-only")
                .env("ANTHROPIC_API_KEY", "test-only")
                .env("OPENAI_API_KEY", "test-only")
                .status().unwrap();
            std::fs::remove_dir_all(&root).unwrap();
            assert!(result.success());
            return;
        }
        let root = env::current_dir().unwrap();
        assert_eq!(
            root,
            PathBuf::from(env::var_os("ISLANDS_FAKE_LAUNCH_TEST").unwrap())
        );
        assert_eq!(env::current_exe().unwrap(), root.join("test-runner"));
        let project = root.join("project");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(root.join("Z's account.json"), "synthetic secret material").unwrap();
        let terminal = root.join("konsole");
        for name in ["llmux", "claude", "konsole"] {
            let path = root.join(name);
            std::fs::write(
                &path,
                r#"#!/bin/sh
set -eu
test "$LLMUX_CONFIG" = "$HOME/Z's account.json"
test "$PWD" = "$HOME/project"
test -z "${LLMUX_URL-}${LLMUX_API_KEY-}${ANTHROPIC_API_KEY-}${OPENAI_API_KEY-}"
"#,
            )
            .unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let make = |operation| {
            prepare(
                operation,
                "claude",
                Some(&project),
                "http://127.0.0.1:3456",
                true,
            )
        };
        assert!(matches!(make("check"), Ok(Prepared::Status(""))));
        let Prepared::Copy { text, .. } = make("copy").unwrap() else {
            panic!("copy")
        };
        assert!(text.contains("LLMUX_CONFIG="));
        assert!(text.contains("Z'\\''s account.json'"));
        assert!(!text.contains("secret material"));
        assert!(!text.contains("test-only"));
        let Prepared::Terminal(mut command) = make("launch").unwrap() else {
            panic!("launch")
        };
        assert_eq!(command.get_program(), terminal);
        assert!(command.status().unwrap().success());
        std::fs::remove_file(root.join("Z's account.json")).unwrap();
        for operation in ["check", "copy", "launch"] {
            assert!(matches!(make(operation), Err(LaunchError::InvalidConfig)));
        }
    }

    #[test]
    fn local_project_launch_never_parses_the_directory_as_a_command() {
        let base = env::temp_dir().join(format!("islands-launch-{}", std::process::id()));
        let project = base.join("a 'single' \"double\" $HOME $(date); \n한글");
        std::fs::create_dir(&base).unwrap();
        std::fs::create_dir(&project).unwrap();
        for (terminal, _) in TERMINALS {
            let find = |name: &str| {
                if matches!(name, "llmux" | "codex") || name == *terminal {
                    available(name)
                } else {
                    None
                }
            };
            let Prepared::Terminal(command) =
                plan("launch", "codex", Some(&project), None, &[], find).unwrap()
            else {
                panic!("terminal")
            };
            assert_eq!(command.get_current_dir(), Some(project.as_path()));
            assert_eq!(command.get_program(), available(terminal).unwrap());
            let args: Vec<_> = command.get_args().collect();
            assert!(args.ends_with(&[
                "/opt/test tools/llmux".as_ref(),
                "run".as_ref(),
                "--codex".as_ref()
            ]));
            assert!(args.iter().all(
                |arg| !arg.to_string_lossy().contains("$(date)") || *arg == project.as_os_str()
            ));
            assert!(!command
                .get_envs()
                .any(|(key, _)| key.to_string_lossy().contains("KEY")));
        }
        let Prepared::Copy { text, .. } =
            plan("copy", "claude", Some(&project), None, &[], available).unwrap()
        else {
            panic!("copy")
        };
        assert!(text.ends_with(" && '/opt/test tools/llmux' run"));
        assert!(text.contains("'\\''single'\\''"));
        std::fs::remove_dir(project).unwrap();
        std::fs::remove_dir(base).unwrap();
    }

    #[test]
    fn invalid_remote_and_missing_launch_inputs_fail_closed() {
        let dir = Some(Path::new("/"));
        for (endpoint, online) in [
            ("https://remote.example", true),
            ("http://localhost:3456", false),
        ] {
            assert!(matches!(
                prepare("launch", "claude", dir, endpoint, online),
                Err(LaunchError::Unavailable)
            ));
        }
        assert!(matches!(
            plan("launch", "sh", dir, None, &[], available),
            Err(LaunchError::InvalidRequest)
        ));
        assert!(matches!(
            plan("launch", "codex", None, None, &[], available),
            Err(LaunchError::MissingProject)
        ));
        assert!(matches!(
            plan("check", "claude", None, None, &[], |_| None),
            Ok(Prepared::Status("llmux"))
        ));
        let no_terminal =
            |key: &str| matches!(key, "llmux" | "claude").then(|| Path::new("/opt").join(key));
        assert!(matches!(
            plan("launch", "claude", dir, None, &[], no_terminal),
            Err(LaunchError::NoTerminal)
        ));
        assert!(matches!(
            plan("copy", "claude", dir, None, &[], no_terminal),
            Ok(Prepared::Copy { .. })
        ));
    }
}
