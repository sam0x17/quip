//! Per-chat MCP views for the `/mcp` manager.

use crate::{
    RuntimePaths,
    execution::{protocol, store_error},
    journal::JournalHandle,
    settings::McpServerSettings,
};
use quip_types::{
    ErrorCode, MAX_MCP_TOOL_DESCRIPTION_BYTES, MAX_MCP_VIEW_BYTES, McpConnectionState,
    McpServerRef, McpServerScope, McpServerView, McpSessionView, McpToolView, ProtocolError,
    ServerResult, Session, SessionId,
};
use std::path::Path;

/// Why a daemon started without an inference endpoint lists no servers.
pub(crate) const NO_ENDPOINT: &str =
    "This daemon has no inference endpoint, so it runs no MCP servers.";
/// Why a child chat's rows are unavailable.
pub(crate) const CHILD: &str = "MCP servers are available only to unrestricted root chats.";
/// Why a child chat cannot use a server that keeps one connection per root
/// chat.
pub(crate) const ROOT_SCOPED: &str = "This server serves root chats only; with connection_scope = \"chat\" each agent gets its own connection.";
/// Why a child chat whose own permissions are narrower than full access
/// cannot use servers with one connection per chat.
pub(crate) const CHILD_RESTRICTED: &str =
    "MCP servers need full agent permissions, which this agent was not given.";
/// Why a root chat without full agent permissions has unavailable rows.
pub(crate) const RESTRICTED: &str = "MCP servers need full agent permissions in Quip settings.";
/// Why a chat that would be the 129th to use MCP servers cannot connect yet.
pub(crate) const TOO_MANY_CHATS: &str = "too many chats are using MCP servers; retry shortly";
/// Why Lightpanda named in settings has no row the daemon can use.
pub(crate) const RESTART_FOR_LIGHTPANDA: &str = "Restart the Quip daemon to start Lightpanda.";
/// The longest target, error or notice a view carries, in bytes.
pub(crate) const MAX_TEXT_BYTES: usize = 4096;

/// The global settings file as views name it.
pub(crate) fn settings_path(paths: &RuntimePaths) -> String {
    paths.config.join("settings.toml").display().to_string()
}

/// The refusal for a deleted chat, which names the command that restores a
/// persistent one.
fn deleted(session_id: SessionId, ephemeral: bool) -> ProtocolError {
    protocol(
        ErrorCode::NotFound,
        // An ephemeral chat cannot be restored.
        if ephemeral {
            "This chat was deleted.".to_owned()
        } else {
            format!("This chat was deleted. Restore it with quip session unarchive {session_id}.")
        },
    )
}

/// Loads the chat a request names from the journal that holds it: the bound
/// ephemeral chat's own journal, or the persistent one. An unknown chat is
/// `NotFound`, and a deleted one is refused with the text binding it shows,
/// so no daemon lists or connects servers for it until it is restored.
pub(crate) async fn chat(
    journal: &JournalHandle,
    session_id: SessionId,
    ephemeral: bool,
) -> Result<Session, ProtocolError> {
    let session = journal
        .call(move |store| store.get_session(session_id))
        .await
        .map_err(store_error)?;
    if session.archived {
        return Err(deleted(session.id, ephemeral));
    }
    Ok(session)
}

/// A journal-only daemon has no executor, so no chat has MCP connections.
/// Unknown and deleted chats are still refused, as by a daemon that runs
/// servers.
pub(crate) async fn journal_only(
    journal: &JournalHandle,
    ephemeral: bool,
    paths: &RuntimePaths,
    session_id: SessionId,
) -> Result<ServerResult, ProtocolError> {
    chat(journal, session_id, ephemeral).await?;
    Ok(ServerResult::McpSession(Box::new(McpSessionView {
        session_id,
        settings_path: settings_path(paths),
        notices: Vec::new(),
        restriction: Some(NO_ENDPOINT.into()),
        servers: Vec::new(),
    })))
}

/// What a view knows about one server in one chat, read without waiting for
/// the server's lock.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Observed<'a> {
    /// The saved enabled flag.
    pub enabled: bool,
    /// Why the chat may not use the server.
    pub unavailable: Option<&'a str>,
    /// A connect started from a view or control is running.
    pub connecting: bool,
    /// Why the last connect failed, under the current settings.
    pub failure: Option<&'a str>,
    /// Whether a session is connected, or `None` when the chat has no
    /// record of the server under its current settings.
    pub connected: Option<bool>,
}

/// The state the manager shows for one server.
pub(crate) fn derive_state(observed: &Observed<'_>) -> McpConnectionState {
    if !observed.enabled {
        McpConnectionState::Disabled
    } else if let Some(reason) = observed.unavailable {
        McpConnectionState::Unavailable {
            reason: reason.to_owned(),
        }
    } else if observed.connecting {
        McpConnectionState::Connecting
    } else if let Some(error) = observed.failure {
        McpConnectionState::Failed {
            error: cut(error, MAX_TEXT_BYTES),
        }
    } else {
        match observed.connected {
            Some(true) => McpConnectionState::Connected,
            Some(false) => McpConnectionState::Disconnected,
            None => McpConnectionState::Starting,
        }
    }
}

/// The command line or URL a server row names. A URL loses its userinfo, and
/// each query value becomes `…`, since settings URLs can carry keys.
pub(crate) fn target(settings: &McpServerSettings) -> String {
    let target = match settings {
        McpServerSettings::Stdio {
            executable, args, ..
        } => std::iter::once(executable.display().to_string())
            .chain(args.iter().cloned())
            .collect::<Vec<_>>()
            .join(" "),
        McpServerSettings::StreamableHttp { url, .. } => redact_url(url),
    };
    cut(&target, MAX_TEXT_BYTES)
}

pub(crate) fn redact_url(url: &str) -> String {
    let (rest, fragment) = match url.split_once('#') {
        Some((rest, fragment)) => (rest, Some(fragment)),
        None => (url, None),
    };
    let (head, query) = match rest.split_once('?') {
        Some((head, query)) => (head, Some(query)),
        None => (rest, None),
    };
    let mut redacted = match head.split_once("://") {
        Some((scheme, remainder)) => {
            let end = remainder.find('/').unwrap_or(remainder.len());
            let (authority, path) = remainder.split_at(end);
            let host = authority
                .rsplit_once('@')
                .map_or(authority, |(_, host)| host);
            format!("{scheme}://{host}{path}")
        }
        None => head.to_owned(),
    };
    if let Some(query) = query {
        redacted.push('?');
        let pairs = query.split('&').map(|pair| match pair.split_once('=') {
            Some((key, _)) => format!("{key}=…"),
            None if pair.is_empty() => String::new(),
            None => "…".to_owned(),
        });
        redacted.push_str(&pairs.collect::<Vec<_>>().join("&"));
    }
    if let Some(fragment) = fragment {
        redacted.push('#');
        redacted.push_str(fragment);
    }
    redacted
}

/// Lightpanda's row, without its attempt and tools. It runs `<executable>
/// mcp` and is set up in the global settings.
pub(crate) fn lightpanda(
    executable: &Path,
    source: &str,
    enabled: bool,
    state: McpConnectionState,
) -> McpServerView {
    McpServerView {
        server: McpServerRef::Lightpanda,
        name: "lightpanda".into(),
        scope: McpServerScope::Global,
        source: source.to_owned(),
        override_source: None,
        transport: None,
        target: cut(&format!("{} mcp", executable.display()), MAX_TEXT_BYTES),
        enabled,
        state,
        attempt: 0,
        tools: Vec::new(),
        tools_omitted: 0,
    }
}

/// A tool as a view lists it: the server's own name and the first line of
/// its description.
pub(crate) fn tool(name: &str, description: &str) -> McpToolView {
    McpToolView {
        name: name.to_owned(),
        description: cut(
            description.lines().next().unwrap_or_default(),
            MAX_MCP_TOOL_DESCRIPTION_BYTES,
        ),
    }
}

/// `text` cut to at most `limit` bytes on a character boundary.
pub(crate) fn cut(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// Keeps a view within [`MAX_MCP_VIEW_BYTES`]: tool descriptions go first,
/// then tools from the servers listing the most, each counted in
/// `tools_omitted`.
pub(crate) fn fit(view: &mut McpSessionView) {
    let mut size = serialized(view);
    if size <= MAX_MCP_VIEW_BYTES {
        return;
    }
    for tool in view.servers.iter_mut().flat_map(|row| &mut row.tools) {
        tool.description.clear();
    }
    size = serialized(view);
    while size > MAX_MCP_VIEW_BYTES {
        let Some(row) = view
            .servers
            .iter_mut()
            .filter(|row| !row.tools.is_empty())
            .max_by_key(|row| row.tools.len())
        else {
            break;
        };
        let tool = row.tools.pop().expect("a row with tools");
        row.tools_omitted = row.tools_omitted.saturating_add(1);
        // The separating comma goes with the tool. A longer omitted count
        // can add a digit, which the final check below catches.
        size = size.saturating_sub(serialized(&tool) + 1);
        if size <= MAX_MCP_VIEW_BYTES {
            size = serialized(view);
        }
    }
}

fn serialized(value: &impl serde::Serialize) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{McpServerRef, McpServerScope, McpServerView, McpTransport};

    #[test]
    fn states_follow_the_manager_precedence() {
        let enabled = Observed {
            enabled: true,
            ..Observed::default()
        };
        let cases = [
            (
                Observed {
                    enabled: false,
                    unavailable: Some("no"),
                    connecting: true,
                    failure: Some("boom"),
                    connected: Some(true),
                },
                McpConnectionState::Disabled,
            ),
            (
                Observed {
                    unavailable: Some("restricted"),
                    connecting: true,
                    failure: Some("boom"),
                    ..enabled
                },
                McpConnectionState::Unavailable {
                    reason: "restricted".into(),
                },
            ),
            (
                Observed {
                    connecting: true,
                    failure: Some("boom"),
                    connected: Some(true),
                    ..enabled
                },
                McpConnectionState::Connecting,
            ),
            (
                Observed {
                    failure: Some("boom"),
                    connected: Some(true),
                    ..enabled
                },
                McpConnectionState::Failed {
                    error: "boom".into(),
                },
            ),
            (
                Observed {
                    connected: Some(true),
                    ..enabled
                },
                McpConnectionState::Connected,
            ),
            (
                Observed {
                    connected: Some(false),
                    ..enabled
                },
                McpConnectionState::Disconnected,
            ),
            (enabled, McpConnectionState::Starting),
        ];
        for (observed, state) in cases {
            assert_eq!(derive_state(&observed), state, "{observed:?}");
        }
    }

    #[test]
    fn targets_name_the_command_or_a_url_without_secrets() {
        assert_eq!(
            redact_url("https://user:secret@catalog.example:8443/mcp?key=abc&mode=x&token#top"),
            "https://catalog.example:8443/mcp?key=…&mode=…&…#top"
        );
        assert_eq!(
            redact_url("http://127.0.0.1:9/mcp"),
            "http://127.0.0.1:9/mcp"
        );
        assert_eq!(redact_url("https://name@host?only"), "https://host?…");
        let stdio = McpServerSettings::Stdio {
            enabled: true,
            executable: "/opt/notes server".into(),
            cwd: "/tmp".into(),
            args: vec!["--stdio".into(), "two words".into()],
            inherit_environment: None,
            connection_scope: Default::default(),
        };
        assert_eq!(target(&stdio), "/opt/notes server --stdio two words");
        let long = McpServerSettings::Stdio {
            enabled: true,
            executable: "/bin/sh".into(),
            cwd: "/tmp".into(),
            args: vec!["é".repeat(MAX_TEXT_BYTES)],
            inherit_environment: None,
            connection_scope: Default::default(),
        };
        let cut = target(&long);
        assert!(cut.len() <= MAX_TEXT_BYTES && cut.starts_with("/bin/sh éé"));
    }

    #[test]
    fn tools_list_a_bounded_first_line() {
        let listed = tool("search", &format!("{}\nmore", "ß".repeat(200)));
        assert_eq!(listed.name, "search");
        assert!(listed.description.len() <= MAX_MCP_TOOL_DESCRIPTION_BYTES);
        assert!(!listed.description.contains('\n'));
        assert_eq!(tool("bare", "").description, "");
    }

    #[test]
    fn a_large_view_loses_descriptions_then_tools_to_fit_its_budget() {
        let row = |name: &str, tools: usize| McpServerView {
            server: McpServerRef::Configured(name.into()),
            name: name.into(),
            scope: McpServerScope::Global,
            source: "/config/settings.toml".into(),
            override_source: None,
            transport: Some(McpTransport::Stdio),
            target: "/bin/server".into(),
            enabled: true,
            state: McpConnectionState::Connected,
            attempt: 1,
            tools: (0..tools)
                .map(|index| McpToolView {
                    name: format!("{index:0>120}"),
                    description: "d".repeat(MAX_MCP_TOOL_DESCRIPTION_BYTES),
                })
                .collect(),
            tools_omitted: 0,
        };
        let mut small = McpSessionView {
            session_id: SessionId::new(),
            settings_path: "/config/settings.toml".into(),
            notices: Vec::new(),
            restriction: None,
            servers: vec![row("a", 3)],
        };
        let before = small.clone();
        fit(&mut small);
        assert_eq!(small, before);

        // Descriptions alone push this view over the budget.
        let mut described = McpSessionView {
            servers: (0..17).map(|index| row(&index.to_string(), 400)).collect(),
            ..before.clone()
        };
        assert!(serialized(&described) > MAX_MCP_VIEW_BYTES);
        fit(&mut described);
        assert!(serialized(&described) <= MAX_MCP_VIEW_BYTES);
        assert!(described.servers.iter().all(|row| row.tools.len() == 400
            && row.tools_omitted == 0
            && row.tools.iter().all(|tool| tool.description.is_empty())));

        // Names alone do too, so tools go from the longest lists.
        let mut named = McpSessionView {
            servers: (0..17)
                .map(|index| row(&index.to_string(), if index == 0 { 1 } else { 1200 }))
                .collect(),
            ..before
        };
        fit(&mut named);
        assert!(serialized(&named) <= MAX_MCP_VIEW_BYTES);
        assert_eq!(named.servers[0].tools.len(), 1);
        let kept = named.servers[1].tools.len();
        assert!(kept < 1200);
        for row in &named.servers[1..] {
            assert_eq!(row.tools.len() + row.tools_omitted as usize, 1200);
            assert!(row.tools.len().abs_diff(kept) <= 1);
        }
    }
}
