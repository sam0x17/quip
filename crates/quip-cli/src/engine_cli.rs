use clap::Subcommand;
use quip_runtime::{Client, RuntimePaths};
use quip_types::{ClientAction, EngineCommand, ServerResult};

#[derive(Subcommand)]
pub(crate) enum EngineAction {
    /// Enable and start the managed inference engine.
    Start,
    /// Stop the managed inference engine and inhibit automatic loading.
    Stop {
        /// Interrupt active or queued inference.
        #[arg(long)]
        force: bool,
    },
    /// Restart the managed inference engine.
    Restart {
        /// Interrupt active or queued inference.
        #[arg(long)]
        force: bool,
    },
    /// Show the backend, automatic loading status, and inference activity.
    Status,
}

pub(crate) async fn run(
    paths: RuntimePaths,
    action: EngineAction,
) -> Result<(), Box<dyn std::error::Error>> {
    let command = match action {
        EngineAction::Start => EngineCommand::Start,
        EngineAction::Stop { force } => EngineCommand::Stop { force },
        EngineAction::Restart { force } => EngineCommand::Restart { force },
        EngineAction::Status => EngineCommand::Status,
    };
    let response = Client::connect(&paths)
        .await?
        .request(ClientAction::Engine(command))
        .await?;
    let ServerResult::Engine(status) = response else {
        return Err("daemon returned the wrong inference engine response".into());
    };
    println!("{}", serde_json::to_string_pretty(&status)?);
    Ok(())
}
