//! `quip session tools`: show or replace a chat's saved tool selection.
//!
//! Without options the command prints the selection the daemon reads for the
//! chat: its own flags with their revision, and the flags of each ancestor
//! that caps it. Any tool option replaces the whole selection under the
//! revision just read; a change another client made in between is read again
//! and replaced once more, so the last writer wins.

use crate::exit::{CliExit, ExitCode, refusal};
use clap::Args;
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use quip_types::*;
use std::error::Error;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub const AFTER_HELP: &str = "\
Without options, prints the chat's selection as JSON: its own flags with the \
revision a change expects, and the flags each ancestor saved, parent first, \
which cap the chat as well. Any tool option replaces the whole selection, so \
an option left out is cleared; --reset clears it all, also a selection this \
build cannot read. The chat and its sub-agents follow a change from their next \
tool call or model request, in a running turn too, without a restart. A \
selection never widens the [tools] settings or the agent permissions.

--tools takes names, or * patterns, of the only tools to enable, or else only \
+name and -name entries, which add a built-in tool to the default ones or \
remove one. --tools \"\" enables none. --no-builtin-tools keeps the agent, Git, \
MCP, Lightpanda and extension tools; --no-tools also turns those off unless \
--tools names them. --exclude-tools turns tools off whatever else enables them. \
A sub-agent always keeps the agent tools that reach its parent.";

#[derive(Args, Debug)]
pub struct ToolsArgs {
    /// The chat whose tool selection to show or replace.
    pub id: SessionId,
    /// Comma-separated allowlist of tool names or patterns (*) to enable
    /// (-t). Only +name/-name entries add to or remove from the defaults.
    #[arg(
        long,
        value_name = "TOOLS",
        allow_hyphen_values = true,
        overrides_with_all = ["tools", "short_tools"]
    )]
    pub tools: Option<String>,
    /// `--tools` as `-t`, a separate argument so that a refused list is
    /// named by the flag as typed. Each overrides the other, so only the
    /// last one given is set.
    #[arg(
        short = 't',
        value_name = "TOOLS",
        allow_hyphen_values = true,
        hide = true,
        overrides_with_all = ["tools", "short_tools"]
    )]
    pub short_tools: Option<String>,
    /// Comma-separated denylist of tool names or patterns (*) to disable.
    #[arg(
        long = "exclude-tools",
        value_name = "TOOLS",
        allow_hyphen_values = true,
        overrides_with = "exclude_tools"
    )]
    pub exclude_tools: Option<String>,
    /// Disable all tools by default (built-in and extension).
    #[arg(long = "no-tools", overrides_with = "no_tools")]
    pub no_tools: bool,
    /// Disable built-in tools by default but keep extension/custom tools enabled.
    #[arg(long = "no-builtin-tools", overrides_with = "no_builtin_tools")]
    pub no_builtin_tools: bool,
    /// Disable MCP servers and their tools.
    #[arg(long = "no-mcp", overrides_with = "no_mcp")]
    pub no_mcp: bool,
    /// Clear the chat's saved selection, so only its ancestors' and the
    /// settings limit its tools.
    #[arg(
        long,
        overrides_with = "reset",
        conflicts_with_all = [
            "tools",
            "short_tools",
            "exclude_tools",
            "no_tools",
            "no_builtin_tools",
            "no_mcp",
        ]
    )]
    pub reset: bool,
}

impl ToolsArgs {
    /// The selection the options ask for, or `None` to show the saved one.
    /// `--no-tools` wins over `--no-builtin-tools`.
    fn flags(&self) -> Result<Option<ToolFlags>> {
        if self.reset {
            return Ok(Some(ToolFlags::default()));
        }
        let (tools_flag, tools) = match (&self.tools, &self.short_tools) {
            (None, Some(tools)) => ("-t", Some(tools)),
            (tools, _) => ("--tools", tools.as_ref()),
        };
        if tools.is_none()
            && self.exclude_tools.is_none()
            && !self.no_tools
            && !self.no_builtin_tools
            && !self.no_mcp
        {
            return Ok(None);
        }
        let flags = ToolFlags {
            tools: tools.map(|tools| parse_tool_list(tools)),
            no_tools: if self.no_tools {
                Some(NoTools::All)
            } else if self.no_builtin_tools {
                Some(NoTools::Builtin)
            } else {
                None
            },
            exclude: self
                .exclude_tools
                .as_deref()
                .map(parse_tool_list)
                .unwrap_or_default(),
            no_mcp: self.no_mcp,
        };
        flags
            .validate_flags(tools_flag, "--exclude-tools")
            .map_err(|problem| CliExit::new(ExitCode::Usage, problem))?;
        Ok(Some(flags))
    }
}

pub async fn run(paths: &RuntimePaths, args: ToolsArgs) -> Result<()> {
    let flags = args.flags()?;
    let mut client = crate::exit::connect(paths).await?;
    // A persistent chat is read without a binding, which would refuse a
    // deleted chat: its selection is shown, and the journal refuses a change.
    // An ephemeral chat's selection is in its memory journal, which only a
    // connection bound to it reads, so a chat the journal does not know is
    // bound and read again.
    let mut state = read(&mut client, args.id).await?;
    if matches!(&state, Err(error) if error.code == ErrorCode::NotFound) {
        bind(&mut client, args.id).await?;
        state = read(&mut client, args.id).await?;
    }
    let Some(flags) = flags else {
        println!(
            "{}",
            serde_json::to_string_pretty(&state.map_err(refusal)?)?
        );
        return Ok(());
    };
    let mut retried = false;
    loop {
        // A selection the daemon cannot decode, the chat's own or an
        // ancestor's, fails the read. Default flags clear the chat's own
        // whatever its revision, so a reset then sends a revision no record
        // holds: a conflict means the chat's own selection is readable, and
        // an ancestor's is the one to clear.
        let (expected_revision, unreadable) = match state {
            Ok(state) => (state.record.revision, None),
            Err(error) if error.code == ErrorCode::Internal && flags.is_default() => {
                (Revision::MAX, Some(error))
            }
            Err(error) => return Err(refusal(error)),
        };
        let request = CommandRequest::new(Command::SetChatTools {
            session_id: args.id,
            expected_revision,
            flags: flags.clone(),
        });
        match (
            client
                .request(ClientAction::Execute(Box::new(request)))
                .await,
            unreadable,
        ) {
            (Ok(result), _) => {
                println!("{}", serde_json::to_string_pretty(&result)?);
                return Ok(());
            }
            // Another client changed the selection after the read. The whole
            // selection is replaced, so it is read again and replaced once more.
            (Err(RuntimeError::Remote(error)), _)
                if error.code == ErrorCode::Conflict && !retried =>
            {
                retried = true;
            }
            (Err(RuntimeError::Remote(error)), Some(unreadable))
                if error.code == ErrorCode::Conflict =>
            {
                return Err(ancestor_refusal(&mut client, args.id, unreadable).await);
            }
            (Err(RuntimeError::Remote(error)), _) => return Err(refusal(error)),
            (Err(error), _) => return Err(error.into()),
        }
        state = read(&mut client, args.id).await?;
    }
}

/// The refusal of a reset whose chat's own selection is readable but an
/// ancestor's is not, naming that ancestor when it can be found.
async fn ancestor_refusal(
    client: &mut Client,
    id: SessionId,
    unreadable: ProtocolError,
) -> Box<dyn Error> {
    match unreadable_ancestor(client, id).await {
        Ok(Some(ancestor)) => CliExit::new(
            ExitCode::Error,
            format!(
                "the tool selection of chat {ancestor}, above this one, cannot be read: {}. \
                 Clear it with quip session tools {ancestor} --reset.",
                unreadable.message
            ),
        )
        .into(),
        Ok(None) | Err(_) => refusal(unreadable),
    }
}

/// The highest ancestor whose selection cannot be read. A chat's read
/// fails when any chat above it has an unreadable selection, so it is the
/// last failing read on the way up.
async fn unreadable_ancestor(client: &mut Client, id: SessionId) -> Result<Option<SessionId>> {
    let mut found = None;
    let mut next = parent(client, id).await?;
    // A chat sits at most this many levels below its root.
    for _ in 0..AgentSettings::MAX_DEPTH {
        let Some(ancestor) = next else { break };
        match read(client, ancestor).await? {
            Err(error) if error.code == ErrorCode::Internal => found = Some(ancestor),
            _ => break,
        }
        next = parent(client, ancestor).await?;
    }
    Ok(found)
}

async fn parent(client: &mut Client, id: SessionId) -> Result<Option<SessionId>> {
    match client
        .request(ClientAction::GetSession { session_id: id })
        .await
    {
        Ok(ServerResult::Session(session)) if session.id == id => Ok(session.parent_id),
        Ok(_) => Err("daemon returned the wrong session".into()),
        Err(RuntimeError::Remote(error)) => Err(refusal(error)),
        Err(error) => Err(error.into()),
    }
}

/// The chat's tool state, or the daemon's refusal to read it.
async fn read(
    client: &mut Client,
    id: SessionId,
) -> Result<std::result::Result<ChatToolsState, ProtocolError>> {
    match client
        .request(ClientAction::GetChatTools { session_id: id })
        .await
    {
        Ok(ServerResult::ChatTools(state)) if state.session_id == id => Ok(Ok(state)),
        Ok(_) => Err("daemon returned the wrong result type".into()),
        Err(RuntimeError::Remote(error)) => Ok(Err(error)),
        Err(error) => Err(error.into()),
    }
}

/// Binds the connection to the chat, which an active ephemeral chat needs.
/// The daemon refuses an unknown chat and a deleted one.
async fn bind(client: &mut Client, id: SessionId) -> Result<()> {
    match client
        .request(ClientAction::BindSession { session_id: id })
        .await
    {
        Ok(ServerResult::BoundSession { session, .. }) if session.id == id => Ok(()),
        Ok(_) => Err("daemon returned the wrong session binding".into()),
        Err(RuntimeError::Remote(error)) => Err(refusal(error)),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Command {
        #[command(flatten)]
        tools: ToolsArgs,
    }

    fn parse(arguments: &[&str]) -> std::result::Result<ToolsArgs, clap::Error> {
        let id = SessionId::new().to_string();
        Command::try_parse_from(
            ["tools", id.as_str()]
                .into_iter()
                .chain(arguments.iter().copied()),
        )
        .map(|command| command.tools)
    }

    fn flags(arguments: &[&str]) -> Option<ToolFlags> {
        parse(arguments).unwrap().flags().unwrap()
    }

    #[test]
    fn no_option_shows_the_selection_and_any_option_replaces_it_whole() {
        assert_eq!(flags(&[]), None);
        assert_eq!(
            flags(&["--exclude-tools", ""]),
            Some(ToolFlags::default()),
            "an empty exclusion still replaces the selection"
        );
        assert_eq!(
            flags(&["--tools", ""]),
            Some(ToolFlags {
                tools: Some(Vec::new()),
                ..ToolFlags::default()
            })
        );
        assert_eq!(flags(&["--reset"]), Some(ToolFlags::default()));
        assert_eq!(
            flags(&[
                "--tools",
                " read , grep,,",
                "--exclude-tools",
                "mcp__*",
                "--no-mcp",
                "--no-builtin-tools",
            ]),
            Some(ToolFlags {
                tools: Some(vec!["read".into(), "grep".into()]),
                no_tools: Some(NoTools::Builtin),
                exclude: vec!["mcp__*".into()],
                no_mcp: true,
            })
        );
    }

    #[test]
    fn the_last_list_wins_and_no_tools_beats_no_builtin_tools() {
        assert_eq!(
            flags(&[
                "-t",
                "read",
                "--tools",
                "-bash",
                "--exclude-tools",
                "a",
                "--exclude-tools=b",
                "--no-tools",
                "--no-builtin-tools",
            ]),
            Some(ToolFlags {
                tools: Some(vec!["-bash".into()]),
                no_tools: Some(NoTools::All),
                exclude: vec!["b".into()],
                no_mcp: false,
            })
        );
        // -t and --tools are one list.
        for arguments in [
            &["--tools", "read", "-t", "-bash"][..],
            &["-t", "read", "--tools", "grep", "-t-bash"],
            &["--tools=read", "-t=-bash"],
        ] {
            assert_eq!(
                flags(arguments),
                Some(ToolFlags {
                    tools: Some(vec!["-bash".into()]),
                    ..ToolFlags::default()
                }),
                "{arguments:?}"
            );
        }
    }

    #[test]
    fn a_list_the_selection_refuses_is_a_usage_error_naming_its_flag_as_typed() {
        for (arguments, problem) in [
            (
                &["-t", "read,+grep"][..],
                "-t: tool names cannot be mixed with +name or -name entries",
            ),
            (
                &["--tools", "+gr*p"][..],
                "--tools: +name and -name entries take exact tool names, not patterns: +gr*p",
            ),
            (
                &["--tools", "read", "-t+gr*p"][..],
                "-t: +name and -name entries take exact tool names, not patterns: +gr*p",
            ),
            (
                &["-t", "read", "--tools=read,-bash"][..],
                "--tools: tool names cannot be mixed with +name or -name entries",
            ),
            (
                &["--exclude-tools", "a\u{7}"][..],
                "--exclude-tools entries must be nonempty single lines of at most 256 bytes",
            ),
        ] {
            let error = parse(arguments).unwrap().flags().unwrap_err();
            assert_eq!(error.to_string(), problem);
            assert_eq!(crate::exit::code_for(error.as_ref()), ExitCode::Usage);
        }
    }

    /// Like a repeated list, a repeated switch is accepted, and it counts
    /// once.
    #[test]
    fn a_repeated_switch_is_accepted() {
        assert_eq!(
            flags(&["--no-mcp", "--no-tools", "--no-mcp", "--no-tools"]),
            Some(ToolFlags {
                no_tools: Some(NoTools::All),
                no_mcp: true,
                ..ToolFlags::default()
            })
        );
        assert_eq!(
            flags(&["--no-builtin-tools", "--no-builtin-tools"]),
            Some(ToolFlags {
                no_tools: Some(NoTools::Builtin),
                ..ToolFlags::default()
            })
        );
        assert_eq!(flags(&["--reset", "--reset"]), Some(ToolFlags::default()));
    }

    #[test]
    fn reset_takes_no_other_option_and_short_forms_other_than_t_are_refused() {
        for option in [
            &["--tools", "read"][..],
            &["-t", "read"],
            &["--exclude-tools", "bash"],
            &["--no-tools"],
            &["--no-builtin-tools"],
            &["--no-mcp"],
        ] {
            let arguments: Vec<&str> = ["--reset"].iter().chain(option).copied().collect();
            let error = parse(&arguments).expect_err("refused");
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
        for short in ["-nt", "-nbt", "-xt"] {
            assert!(parse(&[short]).is_err(), "{short}");
        }
    }
}
