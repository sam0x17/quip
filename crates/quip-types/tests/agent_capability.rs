use quip_types::{AgentCapability, AgentFileAccess, AgentPermissions};

const ALL: [AgentCapability; 6] = [
    AgentCapability::FileRead,
    AgentCapability::FileWrite,
    AgentCapability::Shell,
    AgentCapability::Browser,
    AgentCapability::Spawn,
    AgentCapability::FullAccess,
];

#[test]
fn capabilities_serialize_as_their_keys() {
    for capability in ALL {
        let value = serde_json::to_value(capability).unwrap();
        assert_eq!(value, capability.key());
        assert_eq!(
            serde_json::from_value::<AgentCapability>(value).unwrap(),
            capability
        );
    }
    let labels: Vec<_> = ALL.into_iter().map(AgentCapability::label).collect();
    assert_eq!(
        labels,
        [
            "reading files",
            "file writes",
            "shell commands",
            "browser tools",
            "sub-agents",
            "MCP and extension tools"
        ]
    );
}

#[test]
fn full_access_allows_every_capability_and_research_only_reads() {
    for capability in ALL {
        assert!(capability.allowed_by(AgentPermissions::FULL));
    }
    let allowed: Vec<_> = ALL
        .into_iter()
        .filter(|capability| capability.allowed_by(AgentPermissions::RESEARCH))
        .collect();
    assert_eq!(
        allowed,
        [
            AgentCapability::FileRead,
            AgentCapability::Browser,
            AgentCapability::Spawn
        ]
    );
    let blind = AgentPermissions {
        files: AgentFileAccess::None,
        ..AgentPermissions::RESEARCH
    };
    assert!(!AgentCapability::FileRead.allowed_by(blind));
}
