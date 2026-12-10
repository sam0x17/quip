use super::{AuthReference, CredentialMode, SettingsError, SettingsResult};
use quip_tools::native::mcp::{McpEndpoint, McpSession};
use quip_types::McpTransport;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

const MAX_SERVERS: usize = 16;
const MAX_ITEMS: usize = 128;
const MAX_VALUE_BYTES: usize = 4096;

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct McpSettings {
    pub servers: BTreeMap<String, McpServerSettings>,
}

impl McpSettings {
    pub(super) fn is_empty(&self) -> bool {
        self.servers.is_empty()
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

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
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
    },
    StreamableHttp {
        #[serde(default)]
        enabled: bool,
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auth: Option<AuthReference>,
    },
}

impl McpServerSettings {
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
