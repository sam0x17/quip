use super::{AuthReference, CredentialMode, SettingsError, SettingsResult};
use quip_tools::native::mcp::{McpEndpoint, McpSession, set_identity_environment};
use quip_types::McpTransport;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

const MAX_SERVERS: usize = 16;
const MAX_ITEMS: usize = 128;
const MAX_VALUE_BYTES: usize = 4096;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct McpSettings {
    /// Discover the local Gent installation unless the file names its own
    /// server. A generated definition never becomes a saved server.
    #[serde(skip_serializing_if = "super::is_enabled")]
    pub auto_gent: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub servers: BTreeMap<String, McpServerSettings>,
}

impl Default for McpSettings {
    fn default() -> Self {
        Self {
            auto_gent: true,
            servers: BTreeMap::new(),
        }
    }
}

impl McpSettings {
    pub(super) fn is_empty(&self) -> bool {
        self.auto_gent && self.servers.is_empty()
    }

    pub(super) fn validate(&self) -> SettingsResult<()> {
        if self.servers.len() > MAX_SERVERS {
            return Err(SettingsError::Invalid("too many configured MCP servers"));
        }
        for (name, server) in &self.servers {
            server.validate(name)?;
        }
        Ok(())
    }
}

/// Which chats share one connection to a server.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum McpConnectionScope {
    /// One connection per root chat, which only that chat uses; child
    /// agents never see the server.
    #[default]
    Root,
    /// One connection per chat that may use MCP servers: each root chat and
    /// each child agent with full permissions gets its own, with its own
    /// `QUIP_SESSION_ID`, and a stdio process also gets `QUIP_MCP_SCOPE=chat`.
    Chat,
}

impl McpConnectionScope {
    fn is_root(&self) -> bool {
        *self == Self::Root
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
pub enum McpServerSettings {
    Stdio {
        #[serde(default)]
        enabled: bool,
        executable: PathBuf,
        cwd: PathBuf,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inherit_environment: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "McpConnectionScope::is_root")]
        connection_scope: McpConnectionScope,
    },
    StreamableHttp {
        #[serde(default)]
        enabled: bool,
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auth: Option<AuthReference>,
        #[serde(default, skip_serializing_if = "McpConnectionScope::is_root")]
        connection_scope: McpConnectionScope,
    },
}

/// Why an environment, such as a chat's snapshot, cannot supply the variable
/// an HTTP server reads its bearer token from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CredentialGap {
    /// The variable is not set.
    Unset,
    /// The variable is set to bytes that are not UTF-8 text.
    NotUtf8,
}

impl CredentialGap {
    /// What a chat whose snapshot has this gap reports for `server`: the
    /// server's and the variable's names from the settings and the way to
    /// recover, never a value.
    fn message(self, server: &str, variable: &str) -> String {
        match self {
            Self::Unset => format!(
                "MCP server {server}: {variable} is not set in this chat's environment snapshot. \
                 Run /env refresh from a terminal that sets it."
            ),
            Self::NotUtf8 => format!(
                "MCP server {server}: {variable} in this chat's environment snapshot is not \
                 UTF-8 text. Run /env refresh from a terminal that sets it to UTF-8 text."
            ),
        }
    }
}

impl McpServerSettings {
    /// The variable this server reads its bearer token from when it reads it
    /// from a chat's environment snapshot, by its name in the settings.
    pub fn credential_variable(&self) -> Option<&str> {
        match self {
            Self::StreamableHttp {
                auth: Some(AuthReference::Environment { name }),
                ..
            } => Some(name),
            _ => None,
        }
    }

    /// The variable this server reads its bearer token from, and why
    /// `environment` cannot supply it. `None` when it can, or when the
    /// server reads no credential from the environment. The value is read
    /// only to see that it is UTF-8 text.
    fn credential_gap(
        &self,
        environment: &[(OsString, OsString)],
    ) -> Option<(&str, CredentialGap)> {
        let name = self.credential_variable()?;
        match environment.iter().find(|(key, _)| key == name) {
            None => Some((name, CredentialGap::Unset)),
            Some((_, value)) if value.to_str().is_none() => Some((name, CredentialGap::NotUtf8)),
            Some(_) => None,
        }
    }

    /// [`Self::endpoint`] for the chat whose environment snapshot is
    /// `environment`, failing with the error the server `name` reports for
    /// that chat. A credential the snapshot lacks names the server, the
    /// variable and the recovery (env-robustness), never a value.
    pub(crate) fn chat_endpoint(
        &self,
        name: &str,
        environment: &[(OsString, OsString)],
    ) -> Result<McpEndpoint, String> {
        self.endpoint(environment)
            .map_err(|error| match self.credential_gap(environment) {
                Some((variable, gap)) => gap.message(name, variable),
                None => error.to_string(),
            })
    }

    pub fn enabled(&self) -> bool {
        match self {
            Self::Stdio { enabled, .. } | Self::StreamableHttp { enabled, .. } => *enabled,
        }
    }

    pub fn set_enabled(&mut self, value: bool) {
        match self {
            Self::Stdio { enabled, .. } | Self::StreamableHttp { enabled, .. } => *enabled = value,
        }
    }

    /// Which chats share one connection to this server.
    pub fn connection_scope(&self) -> McpConnectionScope {
        match self {
            Self::Stdio {
                connection_scope, ..
            }
            | Self::StreamableHttp {
                connection_scope, ..
            } => *connection_scope,
        }
    }

    pub fn transport(&self) -> McpTransport {
        match self {
            Self::Stdio { .. } => McpTransport::Stdio,
            Self::StreamableHttp { .. } => McpTransport::StreamableHttp,
        }
    }

    fn validate(&self, name: &str) -> SettingsResult<()> {
        let endpoint = match self {
            Self::Stdio {
                executable,
                cwd,
                args,
                inherit_environment,
                ..
            } => {
                if executable.as_os_str().len() > MAX_VALUE_BYTES
                    || cwd.as_os_str().len() > MAX_VALUE_BYTES
                    || args.len() > MAX_ITEMS
                    || inherit_environment
                        .as_ref()
                        .is_some_and(|names| names.len() > MAX_ITEMS)
                    || args.iter().any(|arg| arg.len() > MAX_VALUE_BYTES)
                {
                    return Err(SettingsError::Invalid(
                        "MCP stdio settings exceed their limits",
                    ));
                }
                for variable in inherit_environment.iter().flatten() {
                    AuthReference::Environment {
                        name: variable.clone(),
                    }
                    .validate()?;
                }
                self.endpoint(&[])?
            }
            Self::StreamableHttp { url, auth, .. } => {
                if let Some(auth) = auth {
                    auth.validate()?;
                }
                McpEndpoint::Http {
                    url: url.clone(),
                    bearer_token: auth.as_ref().map(|_| "placeholder".into()),
                }
            }
        };
        McpSession::new(name.to_owned(), endpoint)
            .map_err(|_| SettingsError::Invalid("invalid MCP server configuration"))?;
        Ok(())
    }

    pub(crate) fn endpoint(
        &self,
        environment: &[(OsString, OsString)],
    ) -> SettingsResult<McpEndpoint> {
        let chat = environment;
        let lookup = |name: &str| {
            environment
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value)
        };
        Ok(match self {
            Self::Stdio {
                executable,
                cwd,
                args,
                inherit_environment,
                ..
            } => {
                let mut environment: Vec<_> = match inherit_environment {
                    Some(names) => names
                        .iter()
                        .filter_map(|name| {
                            lookup(name).map(|value| (OsString::from(name), value.clone()))
                        })
                        .collect(),
                    None => environment.to_vec(),
                };
                environment.retain(|(key, _)| key != "PWD");
                // Quip's own variables come from the chat, whatever the list
                // or the snapshot's captured values say, and the scope
                // marker only from the setting.
                set_identity_environment(
                    &mut environment,
                    chat,
                    self.connection_scope() == McpConnectionScope::Chat,
                );
                environment.push((OsString::from("PWD"), cwd.as_os_str().into()));
                McpEndpoint::Stdio {
                    executable: executable.clone(),
                    cwd: cwd.clone(),
                    args: args.iter().map(OsString::from).collect(),
                    environment,
                    // The user approved this global definition by enabling it,
                    // whatever the executable holds.
                    verify: Vec::new(),
                }
            }
            Self::StreamableHttp { url, auth, .. } => McpEndpoint::Http {
                url: url.clone(),
                bearer_token: auth
                    .as_ref()
                    .map(|auth| {
                        auth.resolve(CredentialMode::Foreground, |name| {
                            lookup(name)?.to_str().map(str::to_owned)
                        })
                    })
                    .transpose()?,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn connection_scope_reads_root_or_chat_and_writes_only_chat() {
        let base = Settings::default().to_toml().unwrap();
        let document = |scope: &str| {
            format!(
                "{base}\n[mcp.servers.gent]\ntransport = \"stdio\"\nexecutable = \"/bin/sh\"\ncwd = \"/\"\n{scope}"
            )
        };
        let read = |scope: &str| {
            Settings::from_toml(&document(scope))
                .map(|settings| settings.mcp.servers["gent"].connection_scope())
        };
        assert_eq!(read("").unwrap(), McpConnectionScope::Root);
        assert_eq!(
            read("connection_scope = \"root\"\n").unwrap(),
            McpConnectionScope::Root
        );
        assert_eq!(
            read("connection_scope = \"chat\"\n").unwrap(),
            McpConnectionScope::Chat
        );
        assert!(read("connection_scope = \"child\"\n").is_err());
        let http = format!(
            "{base}\n[mcp.servers.web]\ntransport = \"streamable_http\"\nurl = \"https://example.com/mcp\"\nconnection_scope = \"chat\"\n"
        );
        assert_eq!(
            Settings::from_toml(&http).unwrap().mcp.servers["web"].connection_scope(),
            McpConnectionScope::Chat
        );

        // The default is left out of the file; `chat` is written.
        let root = Settings::from_toml(&document("connection_scope = \"root\"\n")).unwrap();
        assert!(!root.to_toml().unwrap().contains("connection_scope"));
        let chat = Settings::from_toml(&document("connection_scope = \"chat\"\n")).unwrap();
        assert!(
            chat.to_toml()
                .unwrap()
                .contains("connection_scope = \"chat\"")
        );
    }

    #[test]
    fn only_a_chat_scoped_stdio_server_is_marked_as_serving_one_chat() {
        // The chat's environment forges the marker with every value, and an
        // inherit_environment list may name it: a chat-scoped server gets
        // exactly one `chat`, any other gets none.
        for forged in ["chat", "root", "x", ""] {
            let chat: Vec<(OsString, OsString)> = vec![
                ("PATH".into(), "/usr/bin".into()),
                ("QUIP_MCP_SCOPE".into(), forged.into()),
                (
                    "QUIP_SESSION_ID".into(),
                    "11111111-2222-4333-8444-555555555555".into(),
                ),
                ("QUIP_HOME".into(), "/state".into()),
                ("QUIP_CONFIG_HOME".into(), "/config".into()),
            ];
            for (scope, marker) in [
                (McpConnectionScope::Root, None),
                (McpConnectionScope::Chat, Some("chat")),
            ] {
                for inherit_environment in [
                    None,
                    Some(vec!["QUIP_MCP_SCOPE".into()]),
                    Some(vec!["PATH".into(), "QUIP_MCP_SCOPE".into()]),
                ] {
                    let server = McpServerSettings::Stdio {
                        enabled: true,
                        executable: "/bin/sh".into(),
                        cwd: "/".into(),
                        args: Vec::new(),
                        inherit_environment,
                        connection_scope: scope,
                    };
                    let McpEndpoint::Stdio { environment, .. } = server.endpoint(&chat).unwrap()
                    else {
                        panic!("a stdio endpoint");
                    };
                    let values: Vec<_> = environment
                        .iter()
                        .filter(|(key, _)| key == "QUIP_MCP_SCOPE")
                        .map(|(_, value)| value.to_str().unwrap())
                        .collect();
                    assert_eq!(
                        values,
                        marker.into_iter().collect::<Vec<_>>(),
                        "{scope:?} with {forged:?}"
                    );
                    assert!(
                        environment
                            .iter()
                            .any(|(key, value)| key == "QUIP_SESSION_ID"
                                && value == "11111111-2222-4333-8444-555555555555")
                    );
                }
            }
        }
    }

    #[test]
    fn a_missing_stdio_field_is_named() {
        let base = Settings::default().to_toml().unwrap();
        let without_cwd = format!(
            "{base}\n[mcp.servers.gent]\ntransport = \"stdio\"\nenabled = true\nexecutable = \"/bin/sh\"\n"
        );
        let error = Settings::from_toml(&without_cwd).err().unwrap();
        assert!(
            matches!(&error, SettingsError::MissingSetting(name) if name == "cwd"),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "invalid settings: `cwd` is required but missing"
        );
    }

    fn http(auth: Option<AuthReference>) -> McpServerSettings {
        McpServerSettings::StreamableHttp {
            enabled: true,
            url: "https://catalog.example/mcp".into(),
            auth,
            connection_scope: McpConnectionScope::Root,
        }
    }

    fn variable(name: &str, value: OsString) -> Vec<(OsString, OsString)> {
        vec![
            ("PATH".into(), "/usr/bin:/bin".into()),
            (name.into(), value),
        ]
    }

    #[test]
    fn a_credential_the_environment_lacks_is_named_with_its_recovery_and_no_value() {
        let server = http(Some(AuthReference::Environment {
            name: "CATALOG_TOKEN".into(),
        }));
        assert_eq!(server.credential_variable(), Some("CATALOG_TOKEN"));
        let set = variable("CATALOG_TOKEN", "catalog-secret-value".into());
        assert_eq!(server.credential_gap(&set), None);
        assert!(server.endpoint(&set).ok() == server.chat_endpoint("catalog", &set).ok());
        assert!(server.endpoint(&set).is_ok());
        let unset = variable("OTHER_TOKEN", "catalog-secret-value".into());
        assert_eq!(
            server.credential_gap(&unset),
            Some(("CATALOG_TOKEN", CredentialGap::Unset))
        );
        assert!(server.endpoint(&unset).is_err());
        assert_eq!(
            server.chat_endpoint("catalog", &unset).err().unwrap(),
            "MCP server catalog: CATALOG_TOKEN is not set in this chat's environment snapshot. \
             Run /env refresh from a terminal that sets it."
        );
        let binary = variable("CATALOG_TOKEN", OsString::from_vec(vec![0xff, b'x']));
        assert_eq!(
            server.credential_gap(&binary),
            Some(("CATALOG_TOKEN", CredentialGap::NotUtf8))
        );
        assert!(server.endpoint(&binary).is_err());
        assert_eq!(
            server.chat_endpoint("catalog", &binary).err().unwrap(),
            "MCP server catalog: CATALOG_TOKEN in this chat's environment snapshot is not UTF-8 \
             text. Run /env refresh from a terminal that sets it to UTF-8 text."
        );
        // A credential the snapshot holds but that is unusable keeps the
        // settings' own error.
        let empty = variable("CATALOG_TOKEN", OsString::new());
        assert_eq!(server.credential_gap(&empty), None);
        assert_eq!(
            server.chat_endpoint("catalog", &empty).err().unwrap(),
            server.endpoint(&empty).err().unwrap().to_string()
        );

        // Credentials from a file, no credential and stdio servers read none
        // from the environment.
        let file = http(Some(AuthReference::File {
            path: "/private/token".into(),
        }));
        let stdio = McpServerSettings::Stdio {
            enabled: true,
            executable: "/bin/sh".into(),
            cwd: "/".into(),
            args: Vec::new(),
            inherit_environment: Some(vec!["CATALOG_TOKEN".into()]),
            connection_scope: McpConnectionScope::Root,
        };
        for server in [file, http(None), stdio] {
            assert_eq!(server.credential_variable(), None);
            assert_eq!(server.credential_gap(&unset), None);
        }
    }
}
