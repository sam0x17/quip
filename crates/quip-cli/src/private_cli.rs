//! A private session can only select an existing root. No import, creation,
//! automatic update, foreground retry or restoration of a previous draft.
use crate::{connect_cli, exit, settings_tui};
use quip_runtime::{RuntimePaths, TOOL_PROCESS_VARIABLE, service::ServiceSpec};
use quip_types::{ClientAction, ServerResult, Session, SessionId};
use std::{io::IsTerminal, sync::Arc, time::Duration};

const UNAVAILABLE: &str = "Choose a single saved local chat by exact name or full session ID.";
const LOCAL: &str =
    "Private input requires a local terminal and an installed Quip client and service.";

// The updater may represent an initial Cargo launcher by a staged copy.
// Private review requires the running image itself to be registered. The
// server independently checks its mapping and both foreground sockets.
fn installed_image(paths: &RuntimePaths) -> Option<bool> {
    let image = std::env::current_exe().ok()?;
    let home = std::env::var_os("HOME")?;
    ServiceSpec::for_current_user(paths.clone(), image, home.into())
        .ok()?
        .registered_client()
        .ok()
}

fn matches_saved(session: &Session, selected: SessionId, chat: &str) -> bool {
    session.id == selected
        && !selected.0.is_nil()
        && session.root_id == selected
        && session.parent_id.is_none()
        && !session.archived
        && !session.active_branch.0.is_nil()
        && chat
            .parse::<SessionId>()
            .map_or_else(|_| session.name == chat, |id| id == selected)
}

pub(super) async fn run(paths: RuntimePaths, chat: &str) -> Result<(), Box<dyn std::error::Error>> {
    if paths.is_remote()
        || !std::io::stdin().is_terminal()
        || !std::io::stdout().is_terminal()
        || !std::io::stderr().is_terminal()
        || [
            TOOL_PROCESS_VARIABLE,
            "SSH_CLIENT",
            "SSH_CONNECTION",
            "SSH_TTY",
        ]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
    {
        return Err(LOCAL.into());
    }
    if installed_image(&paths) != Some(true) {
        return Err("Private input requires the active installed Quip executable. Check quip daemon status and launch that executable directly.".into());
    }
    let options = quip_tui::ClientOptions {
        registered_client: true,
        source: Some(Arc::new(settings_tui::SettingsSource)),
        ..Default::default()
    };
    let mut client = exit::connect(&paths).await?;
    if client.local_review_peer().is_none() {
        return Err(LOCAL.into());
    }
    // Use only the read-only ID/name lookup shared with connect. Its other
    // entry point can start a chat when the requested one is absent.
    let lookup = async {
        let selected = connect_cli::find_saved(&mut client, chat, None)
            .await
            .ok()?;
        let ServerResult::Session(session) = client
            .request(ClientAction::GetSession {
                session_id: selected,
            })
            .await
            .ok()?
        else {
            return None;
        };
        matches_saved(&session, selected, chat).then_some((selected, session.active_branch))
    };
    let (root, branch) = tokio::time::timeout(Duration::from_secs(10), lookup)
        .await
        .map_err(|_| "Private chat lookup timed out.")?
        .ok_or(UNAVAILABLE)?;
    drop(client);
    quip_tui::run_native_secrets(paths, root, branch, options).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, Arguments, chat_target};
    use clap::Parser;

    #[test]
    fn private_only_takes_one_saved_chat() {
        for chat in ["dev project", &SessionId::new().to_string()] {
            let args = Arguments::try_parse_from(["quip", "private", chat]).unwrap();
            assert!(chat_target(&args).unwrap().is_none());
            assert!(matches!(args.command, Some(Action::Private { chat: text }) if text == chat));
        }
        for args in [
            &["private"][..],
            &["private", "one", "two"],
            &["private", " "],
            &["private", "project\nother"],
            &["private", "one", "--tui-mode", "regular"],
            &["--updated-from", "1", "private", "one"],
            &["--resume", "private", "one"],
            &["--print", "private", "one"],
            &["--mode", "rpc", "private", "one"],
            &["--model", "some-model", "private", "one"],
        ] {
            if let Ok(args) =
                Arguments::try_parse_from(["quip"].into_iter().chain(args.iter().copied()))
            {
                assert!(chat_target(&args).is_err());
            }
        }
    }
}
