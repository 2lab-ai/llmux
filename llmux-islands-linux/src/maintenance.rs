//! Package-owner-aware maintenance for the Linux Islands shell.
//!
//! Arch packages own `/usr` files. This adapter therefore never invokes
//! pacman, sudo, or an AUR helper: package-managed installations receive a
//! precise instruction which the UI records as a terminal no-change receipt.
//! Homebrew installations delegate to the existing `llmux` maintenance CLI.
//! Self-managed installs are never changed: they get a message instead.

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use llmux_islands_core::ReleaseChannel;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOwner {
    Pacman { package: String },
    Homebrew,
    SelfManaged,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallEvidence {
    pub executable: PathBuf,
    pub home_dir: Option<PathBuf>,
    pub pacman_package: Option<String>,
    pub homebrew_prefixes: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaintenanceIntent {
    Update,
    ChangeChannel(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceDisposition {
    Completed,
    Instruction,
    VerifiedArtifactRequired,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaintenanceReport {
    pub owner: InstallOwner,
    pub disposition: MaintenanceDisposition,
    pub message: String,
    /// A non-privileged command the caller may execute after confirmation.
    /// Package-manager instructions deliberately leave this as `None`.
    pub command: Option<Vec<OsString>>,
}

pub fn classify_install_owner(evidence: &InstallEvidence) -> InstallOwner {
    if let Some(package) = evidence
        .pacman_package
        .as_deref()
        .map(str::trim)
        .filter(|package| !package.is_empty())
    {
        return InstallOwner::Pacman {
            package: package.to_string(),
        };
    }

    if evidence
        .homebrew_prefixes
        .iter()
        .any(|prefix| evidence.executable.starts_with(prefix))
        || evidence
            .executable
            .components()
            .any(|component| matches!(component, Component::Normal(value) if value == "Cellar" || value == ".linuxbrew"))
    {
        return InstallOwner::Homebrew;
    }

    if evidence.home_dir.as_deref().is_some_and(|home| {
        evidence.executable.starts_with(home.join(".local/bin"))
            || evidence
                .executable
                .starts_with(home.join(".local/lib/llmux"))
    }) {
        return InstallOwner::SelfManaged;
    }

    InstallOwner::Unknown
}

pub fn plan_maintenance(owner: &InstallOwner, intent: MaintenanceIntent) -> MaintenanceReport {
    let channel = match &intent {
        MaintenanceIntent::ChangeChannel(channel)
            if !matches!(channel.as_str(), "stable" | "preview") =>
        {
            return MaintenanceReport {
                owner: owner.clone(),
                disposition: MaintenanceDisposition::Failed,
                message: "Unsupported release channel; no files were changed".to_string(),
                command: None,
            };
        }
        MaintenanceIntent::ChangeChannel(channel) => Some(channel.as_str()),
        MaintenanceIntent::Update => None,
    };

    match owner {
        InstallOwner::Pacman { package } => {
            let message = match channel {
                None => format!(
                    "Package-managed install. Run `sudo pacman -Syu {package}` (or update it with the AUR helper that installed it). No files were changed"
                ),
                Some("stable") => "Package-managed install. Install `llmux-islands` and the matching stable `llmux` package with pacman or your AUR helper. No files were changed".to_string(),
                Some("preview") => "Package-managed install. Install `llmux-islands-preview` and the matching preview `llmux` package with pacman or your AUR helper. No files were changed".to_string(),
                Some(_) => unreachable!("channel was validated above"),
            };
            MaintenanceReport {
                owner: owner.clone(),
                disposition: MaintenanceDisposition::Instruction,
                message,
                command: None,
            }
        }
        InstallOwner::Homebrew => {
            let mut command = Vec::new();
            match channel {
                None => command.push(OsString::from("update")),
                Some(channel) => {
                    command.push(OsString::from("channel"));
                    command.push(OsString::from(channel));
                }
            }
            MaintenanceReport {
                owner: owner.clone(),
                disposition: MaintenanceDisposition::Completed,
                message: "Ready to delegate maintenance to the installed llmux CLI".to_string(),
                command: Some(command),
            }
        }
        InstallOwner::SelfManaged => MaintenanceReport {
            owner: owner.clone(),
            disposition: MaintenanceDisposition::VerifiedArtifactRequired,
            message: "A signed release manifest and matching SHA-256 artifact are required before a self-managed install can be changed; no files were changed".to_string(),
            command: None,
        },
        InstallOwner::Unknown => MaintenanceReport {
            owner: owner.clone(),
            disposition: MaintenanceDisposition::Failed,
            message: "Could not determine the install owner; no files were changed".to_string(),
            command: None,
        },
    }
}

/// Inspect the running executable without changing machine state.
pub fn inspect_install_owner(executable: &Path) -> InstallOwner {
    let pacman_package = Command::new("pacman")
        .args(["-Qo", "--"])
        .arg(executable)
        .env("LC_ALL", "C")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| parse_pacman_owner(&String::from_utf8_lossy(&output.stdout)));
    let home_dir = std::env::var_os("HOME").map(PathBuf::from);
    let mut homebrew_prefixes = vec![
        PathBuf::from("/home/linuxbrew/.linuxbrew"),
        PathBuf::from("/opt/homebrew"),
        PathBuf::from("/usr/local/Homebrew"),
    ];
    if let Some(home) = &home_dir {
        homebrew_prefixes.push(home.join(".linuxbrew"));
    }
    classify_install_owner(&InstallEvidence {
        executable: executable.to_path_buf(),
        home_dir,
        pacman_package,
        homebrew_prefixes,
    })
}

/// Execute only a non-privileged Homebrew delegation. The CLI is resolved
/// through the absolute Homebrew installation prefix; `$PATH` is never used.
/// Pacman and self-managed reports are messages that change nothing.
pub fn execute_maintenance(executable: &Path, intent: MaintenanceIntent) -> MaintenanceReport {
    let owner = inspect_install_owner(executable);
    let mut report = plan_maintenance(&owner, intent);
    let Some(command) = report.command.take() else {
        return report;
    };
    if command.is_empty() {
        report.disposition = MaintenanceDisposition::Failed;
        report.message = "Invalid maintenance command; no files were changed".to_string();
        return report;
    }
    let Some(mut program) = resolve_homebrew_llmux(executable) else {
        report.disposition = MaintenanceDisposition::Failed;
        report.message =
            "Could not verify the installed Homebrew llmux command; no files were changed"
                .to_string();
        return report;
    };
    match program.args(&command).output() {
        Ok(output) if output.status.success() => {
            report.disposition = MaintenanceDisposition::Completed;
            report.message = summarized_process_output(&output.stdout, "Maintenance completed");
        }
        Ok(output) => {
            report.disposition = MaintenanceDisposition::Failed;
            report.message = summarized_process_output(&output.stderr, "Maintenance failed");
        }
        Err(_) => {
            report.disposition = MaintenanceDisposition::Failed;
            report.message = "Could not launch the installed llmux maintenance command".to_string();
        }
    }
    report
}

struct CaskRelease {
    prefix: PathBuf,
    channel: ReleaseChannel,
    version: String,
    formula: &'static str,
}

// Only recognize the exact layout under an already recognized Homebrew prefix.
// A directory named Caskroom is never sufficient evidence to run brew.
fn cask_release(executable: &Path) -> Option<CaskRelease> {
    let prefix = infer_homebrew_prefix(executable)?;
    let mut parts = executable
        .strip_prefix(prefix.join("Caskroom"))
        .ok()?
        .iter();
    let (channel, formula, fields) = match parts.next()?.to_str()? {
        "llmux-islands" => (ReleaseChannel::Stable, "llmux", 3),
        "llmux-islands-preview" => (ReleaseChannel::Preview, "llmux-preview", 4),
        _ => return None,
    };
    let version = parts.next()?.to_str()?;
    if parts.next()? != "llmux-islands-linux"
        || parts.next().is_some()
        || version.split('.').count() != fields
        || version
            .split('.')
            .any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some(CaskRelease {
        prefix,
        channel,
        version: version.into(),
        formula,
    })
}

pub(crate) fn installed_release(
    owner: &str,
    channel: ReleaseChannel,
) -> (ReleaseChannel, &'static str) {
    static CASK: std::sync::OnceLock<Option<CaskRelease>> = std::sync::OnceLock::new();
    if owner == "homebrew" {
        if let Some(cask) = CASK.get_or_init(|| cask_release(&std::env::current_exe().ok()?)) {
            return (cask.channel, &cask.version);
        }
    }
    (channel, env!("CARGO_PKG_VERSION"))
}

pub(crate) fn cask_autostart_link(executable: &Path) -> Option<PathBuf> {
    let link = cask_release(executable)?
        .prefix
        .join("bin/llmux-islands-linux");
    let metadata = link.symlink_metadata().ok()?;
    (metadata.is_symlink()
        && metadata.uid() == executable.metadata().ok()?.uid()
        && link.canonicalize().ok()? == executable.canonicalize().ok()?)
    .then_some(link)
}

fn resolve_homebrew_llmux(executable: &Path) -> Option<Command> {
    let prefix = infer_homebrew_prefix(executable)?;
    let canonical_prefix = prefix.canonicalize().ok()?;
    let cask = executable.iter().any(|name| name == "Caskroom");
    let formula = if cask {
        cask_release(executable)?.formula
    } else {
        "llmux"
    };
    let brew = canonical_prefix.join("bin/brew");
    if !brew.is_file() || (cask && !brew.canonicalize().ok()?.starts_with(&canonical_prefix)) {
        return None;
    }
    let output = Command::new(&brew)
        .args(["--prefix", formula])
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = std::str::from_utf8(&output.stdout).ok()?;
    let mut lines = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let formula_prefix = PathBuf::from(lines.next()?);
    if lines.next().is_some() || !formula_prefix.is_absolute() {
        return None;
    }
    let canonical_formula = formula_prefix.canonicalize().ok()?;
    if !canonical_formula.starts_with(&canonical_prefix) {
        return None;
    }
    let cli = canonical_formula.join("bin/llmux").canonicalize().ok()?;
    if !cli.starts_with(&canonical_prefix) || !cli.is_file() {
        return None;
    }
    let mut program = Command::new(&cli);
    if cask {
        let cellar = canonical_prefix.join("Cellar").join(formula);
        if !canonical_formula.starts_with(cellar) || !cli.starts_with(canonical_formula) {
            return None;
        }
        // Desktop launchers may omit brew from PATH. The CLI calls it by name.
        let mut path = vec![canonical_prefix.join("bin")];
        if let Some(original) = std::env::var_os("PATH") {
            path.extend(std::env::split_paths(&original));
        }
        program.env("PATH", std::env::join_paths(path).ok()?);
    }
    Some(program)
}

fn infer_homebrew_prefix(executable: &Path) -> Option<PathBuf> {
    let mut candidates = vec![
        PathBuf::from("/home/linuxbrew/.linuxbrew"),
        PathBuf::from("/opt/homebrew"),
        PathBuf::from("/usr/local/Homebrew"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join(".linuxbrew"));
    }
    if let Some(candidate) = candidates
        .into_iter()
        .find(|candidate| executable.starts_with(candidate))
    {
        return Some(candidate);
    }
    executable
        .ancestors()
        .find(|ancestor| ancestor.file_name().is_some_and(|name| name == "Cellar"))
        .and_then(Path::parent)
        .map(Path::to_path_buf)
}

fn parse_pacman_owner(output: &str) -> Option<String> {
    let owner = output.split_once(" is owned by ")?.1.trim();
    let mut words = owner.split_whitespace();
    let package = words.next()?.trim();
    (!package.is_empty()).then(|| package.to_string())
}

fn summarized_process_output(output: &[u8], fallback: &str) -> String {
    let text = String::from_utf8_lossy(output);
    let line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(fallback);
    let lowered = line.to_ascii_lowercase();
    if [
        "authorization",
        "bearer ",
        "api_key",
        "api-key",
        "x-api-key",
        "access_token",
        "refresh_token",
    ]
    .iter()
    .any(|marker| lowered.contains(marker))
    {
        "[REDACTED]".to_string()
    } else {
        line.chars()
            .filter(|character| !character.is_control())
            .take(512)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{cask_release, parse_pacman_owner, ReleaseChannel};
    use std::path::Path;

    #[test]
    fn cask_identity_is_bound_to_the_prefix_token_and_version() {
        let root = Path::new("/home/linuxbrew/.linuxbrew/Caskroom");
        for (token, version, channel, formula) in [
            ("llmux-islands", "0.2.28", ReleaseChannel::Stable, "llmux"),
            (
                "llmux-islands-preview",
                "2026.12.15.0849",
                ReleaseChannel::Preview,
                "llmux-preview",
            ),
        ] {
            let path = root.join(token).join(version).join("llmux-islands-linux");
            let release = cask_release(&path).unwrap();
            assert_eq!(
                (release.channel, release.version.as_str(), release.formula),
                (channel, version, formula)
            );
        }
        for invalid in [
            "/tmp/Caskroom/llmux-islands/0.2.28/llmux-islands-linux",
            "another-cask/0.2.28/llmux-islands-linux",
            "llmux-islands-preview/0.2.28/llmux-islands-linux",
            "llmux-islands/0.x.28/llmux-islands-linux",
            "llmux-islands/0.2.28/other",
            "llmux-islands/0.2.28/bin/llmux-islands-linux",
        ] {
            assert!(cask_release(&root.join(invalid)).is_none());
        }
    }

    #[test]
    fn parses_the_package_name_from_pacman_qo() {
        assert_eq!(
            parse_pacman_owner(
                "/usr/bin/llmux-islands-linux is owned by llmux-islands-git 0.1.0-1\n"
            ),
            Some("llmux-islands-git".to_string())
        );
        assert_eq!(
            parse_pacman_owner("llmux-islands-git 0.1.0-1 owns /usr/bin/llmux-islands-linux\n"),
            None,
            "unexpected formats must fail safe"
        );
    }
}
