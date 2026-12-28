//! Opt-in MCP tools for existing local services. Discovery never loads a model.
mod ace;
mod comfy;
mod files;
mod protocol;
mod service;

use clap::Args;
use quip_types::{JobId, SessionId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use service::Service;
use std::{path::PathBuf, time::Duration};
use tokio::time::{Instant, sleep, timeout};

type Result<T> = std::result::Result<T, &'static str>;
const MAX_PNG: usize = 16 * 1024 * 1024;
const MAX_FLAC: usize = 192 * 1024 * 1024;
const UNCONFIRMED: &str =
    "The job may already be running. Do not submit again until you check the media service.";

#[derive(Args)]
pub(crate) struct Options {
    /// Private absolute output directory on the daemon host.
    #[arg(long)]
    output_dir: PathBuf,
    /// Enable Z-Image-Turbo on this local ComfyUI port (usually 8188).
    #[arg(long, required_unless_present = "ace_port", value_parser = clap::value_parser!(u16).range(1..))]
    comfy_port: Option<u16>,
    /// Offer an optional abliterated Z-Image text encoder by installed .safetensors filename.
    #[arg(long, requires = "comfy_port")]
    abliterated_encoder: Option<String>,
    /// Enable local ACE Music v1 Flash (<https://acemusic.ai>) on this port (usually 23765).
    #[arg(long, required_unless_present = "comfy_port", value_parser = clap::value_parser!(u16).range(1..))]
    ace_port: Option<u16>,
}

struct Server {
    directory: PathBuf,
    comfy: Option<Service>,
    alternate: Option<String>,
    ace: Option<Service>,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Image,
    Music,
}

#[derive(Serialize, Deserialize)]
struct Job {
    kind: Kind,
    port: u16,
    remote: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    job_id: JobId,
}

pub(crate) async fn serve(
    options: &Options,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let session = std::env::var(quip_tools::SESSION_ID_VARIABLE)
        .ok()
        .and_then(|s| s.parse::<SessionId>().ok())
        .ok_or("Configure this server in Quip's MCP settings to supply a chat ID.")?;
    let server = Server::new(options, session)?;
    protocol::run(&server, tokio::io::stdin(), tokio::io::stdout()).await?;
    Ok(())
}

impl Server {
    fn new(options: &Options, session: SessionId) -> Result<Self> {
        if let Some(name) = &options.abliterated_encoder
            && (!name.ends_with(".safetensors")
                || name.starts_with('.')
                || name.len() > 255
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
        {
            return Err("Use a .safetensors filename without directories or spaces.");
        }
        if options.ace_port == options.comfy_port {
            return Err(
                "Set at least one media port and use distinct ports for different services.",
            );
        }
        Ok(Self {
            directory: files::chat_directory(&options.output_dir, session)?,
            comfy: options.comfy_port.map(Service::new).transpose()?,
            alternate: options.abliterated_encoder.clone(),
            ace: options.ace_port.map(Service::new).transpose()?,
        })
    }

    fn tools(&self) -> Vec<Value> {
        let mut tools = Vec::new();
        if self.comfy.is_some() {
            tools.push(comfy::tool(self.alternate.is_some()));
        }
        if self.ace.is_some() {
            tools.push(ace::tool());
        }
        tools.push(json!({
            "name":"media_result",
            "description":"Wait for an existing job in this chat. Repeat with the same job_id while pending. Returns a saved file path and shows image previews. Reuse to view a finished image again.",
            "inputSchema":{"type":"object","properties":{"job_id":{"type":"string"}},"required":["job_id"],"additionalProperties":false}
        }));
        tools
    }

    fn service(&self, kind: Kind) -> Result<&Service> {
        match kind {
            Kind::Image => self.comfy.as_ref(),
            Kind::Music => self.ace.as_ref(),
        }
        .ok_or("This media service is disabled.")
    }

    async fn call(&self, name: &str, args: Value) -> Result<Vec<Value>> {
        let kind = match name {
            "generate_image" => Kind::Image,
            "generate_music" => Kind::Music,
            "media_result" => {
                let lookup: Lookup =
                    serde_json::from_value(args).map_err(|_| "Pass only the returned job_id.")?;
                return self.result(lookup.job_id).await;
            }
            _ => return Err("Unknown media tool."),
        };
        let service = self.service(kind)?;
        // Only the explicit create tools submit work. A slow poll, dropped
        // connection or daemon restart must never create a second job.
        let remote = timeout(Duration::from_secs(40), async {
            match kind {
                Kind::Image => comfy::start(service, args, self.alternate.as_deref()).await,
                Kind::Music => ace::start(service, args).await,
            }
        })
        .await
        .map_err(|_| UNCONFIRMED)??;
        let job = Job {
            kind,
            port: service.port,
            remote,
        };
        let id = JobId::new();
        files::record(&self.directory, id, &job)?;
        Ok(pending(id))
    }

    async fn result(&self, id: JobId) -> Result<Vec<Value>> {
        let job = files::lookup(&self.directory, id)?;
        let service = self.service(job.kind)?;
        if service.port != job.port {
            return Err("Restore the original media service port to check this job.");
        }
        if let Some(blocks) = files::cached(&self.directory, id, job.kind)? {
            return Ok(blocks);
        }
        // Leave room inside the MCP client's 60-second deadline for reading
        // and storing the file, even when the last request takes a while.
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let poll = async {
                match job.kind {
                    Kind::Image => comfy::result(service, &job.remote).await,
                    Kind::Music => ace::result(service, &job.remote).await,
                }
            };
            if let Some(bytes) = tokio::time::timeout_at(until + Duration::from_secs(20), poll)
                .await
                .map_err(|_| "Result request timed out. Check this job again.")??
            {
                return files::save(&self.directory, id, job.kind, &bytes);
            }
            if Instant::now() >= until {
                return Ok(pending(id));
            }
            sleep(Duration::from_secs(2)).await;
        }
    }
}

fn pending(id: JobId) -> Vec<Value> {
    let receipt = json!({"job_id":id,"status":"pending","next":"Call media_result with this job_id. Do not submit again."});
    vec![json!({"type":"text","text":receipt.to_string()})]
}
