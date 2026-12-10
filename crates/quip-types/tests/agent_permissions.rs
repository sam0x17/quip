use quip_types::{AgentFileAccess, AgentPermissions};

const NO_SHELL: AgentPermissions = AgentPermissions {
    shell: false,
    ..AgentPermissions::FULL
};

#[test]
fn a_summary_names_what_full_access_would_add() {
    assert_eq!(AgentPermissions::FULL.summary(), "full access");
    assert_eq!(
        AgentPermissions::RESEARCH.summary(),
        "read files, no shell commands"
    );
    assert_eq!(NO_SHELL.summary(), "no shell commands");
    assert_eq!(
        AgentPermissions {
            files: AgentFileAccess::None,
            shell: false,
            browser: false,
            spawn: false,
        }
        .summary(),
        "no file access, no shell commands, no browser tools, no sub-agents"
    );
}
