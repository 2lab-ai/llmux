use std::path::PathBuf;

use llmux_islands_linux::maintenance::{
    classify_install_owner, plan_maintenance, InstallEvidence, InstallOwner,
    MaintenanceDisposition, MaintenanceIntent,
};

fn evidence(executable: &str) -> InstallEvidence {
    InstallEvidence {
        executable: PathBuf::from(executable),
        home_dir: Some(PathBuf::from("/home/alice")),
        pacman_package: None,
        homebrew_prefixes: vec![PathBuf::from("/home/linuxbrew/.linuxbrew")],
    }
}

#[test]
fn pacman_ownership_wins_and_never_plans_an_in_place_write() {
    let mut input = evidence("/usr/bin/llmux-islands-linux");
    input.pacman_package = Some("llmux-islands-git".to_string());

    let owner = classify_install_owner(&input);
    assert_eq!(
        owner,
        InstallOwner::Pacman {
            package: "llmux-islands-git".to_string()
        }
    );

    let report = plan_maintenance(&owner, MaintenanceIntent::Update);
    assert_eq!(report.disposition, MaintenanceDisposition::Instruction);
    assert!(
        report.command.is_none(),
        "the app must not invoke sudo/pacman"
    );
    assert!(report.message.contains("pacman -Syu llmux-islands-git"));
    assert!(report.message.contains("No files were changed"));
}

#[test]
fn channel_change_is_package_aware_and_confirmation_safe() {
    let owner = InstallOwner::Pacman {
        package: "llmux-islands-git".to_string(),
    };

    let stable = plan_maintenance(&owner, MaintenanceIntent::ChangeChannel("stable".into()));
    let preview = plan_maintenance(&owner, MaintenanceIntent::ChangeChannel("preview".into()));

    assert_eq!(stable.disposition, MaintenanceDisposition::Instruction);
    assert_eq!(preview.disposition, MaintenanceDisposition::Instruction);
    assert!(stable.message.contains("llmux-islands"));
    assert!(preview.message.contains("llmux-islands-preview"));
    assert!(stable.command.is_none());
    assert!(preview.command.is_none());
}

#[test]
fn ownership_classification_distinguishes_homebrew_self_managed_and_unknown() {
    assert_eq!(
        classify_install_owner(&evidence(
            "/home/linuxbrew/.linuxbrew/Cellar/llmux-islands/0.2.16/bin/llmux-islands-linux"
        )),
        InstallOwner::Homebrew
    );
    assert_eq!(
        classify_install_owner(&evidence("/home/alice/.local/bin/llmux-islands-linux")),
        InstallOwner::SelfManaged
    );
    assert_eq!(
        classify_install_owner(&evidence("/opt/custom/llmux-islands-linux")),
        InstallOwner::Unknown
    );
}

#[test]
fn homebrew_plan_contains_only_arguments_for_an_absolute_resolved_cli() {
    let report = plan_maintenance(&InstallOwner::Homebrew, MaintenanceIntent::Update);

    assert_eq!(report.disposition, MaintenanceDisposition::Completed);
    assert_eq!(report.command, Some(vec!["update".into()]));
    assert_ne!(
        report.command.as_ref().and_then(|parts| parts.first()),
        Some(&"llmux".into()),
        "production must never PATH-resolve the credential-bearing CLI"
    );
}

#[test]
fn a_self_managed_install_gets_a_message_and_no_command() {
    let report = plan_maintenance(&InstallOwner::SelfManaged, MaintenanceIntent::Update);

    assert_eq!(
        report.disposition,
        MaintenanceDisposition::VerifiedArtifactRequired
    );
    assert!(report.command.is_none());
    assert!(report.message.contains("no files were changed"));
}
