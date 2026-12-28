//! Opt-in MCP tools for existing local services. Discovery never loads a model.
mod ace;
mod comfy;
mod files;
mod image_setup;
mod install_music;
mod managed;
pub(crate) use managed::install;
use managed::progress;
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
    #[arg(long, hide = true, conflicts_with_all = ["comfy_port", "ace_port", "abliterated_encoder"])]
    managed: Option<Kind>,
    /// Enable Z-Image-Turbo on this local ComfyUI port (usually 8188).
    #[arg(long, required_unless_present_any = ["ace_port","managed"], value_parser = clap::value_parser!(u16).range(1..))]
    comfy_port: Option<u16>,
    /// Offer an optional abliterated Z-Image text encoder by installed .safetensors filename.
    #[arg(long, requires = "comfy_port")]
    abliterated_encoder: Option<String>,
    /// Enable local ACE Music v1 Flash (<https://acemusic.ai>) on this port (usually 23765).
    #[arg(long, required_unless_present_any = ["comfy_port","managed"], value_parser = clap::value_parser!(u16).range(1..))]
    ace_port: Option<u16>,
}

struct Server {
    directory: PathBuf,
    managed: Option<managed::Managed>,
    comfy: Option<Service>,
    alternate: Option<String>,
    ace: Option<Service>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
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
        if options.managed.is_none() && options.ace_port == options.comfy_port {
            return Err(
                "Set at least one media port and use distinct ports for different services.",
            );
        }
        Ok(Self {
            managed: options
                .managed
                .map(|kind| managed::Managed::new(&options.output_dir, kind))
                .transpose()?,
            directory: files::chat_directory(&options.output_dir, session)?,
            comfy: options.comfy_port.map(Service::new).transpose()?,
            alternate: options.abliterated_encoder.clone(),
            ace: options.ace_port.map(Service::new).transpose()?,
        })
    }

    fn tools(&self) -> Vec<Value> {
        let mut tools = Vec::new();
        if self.comfy.is_some() || self.managed.as_ref().is_some_and(|m| m.kind == Kind::Image) {
            tools.push(comfy::tool(self.alternate.is_some()));
        }
        if self.ace.is_some() || self.managed.as_ref().is_some_and(|m| m.kind == Kind::Music) {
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
                if let Some(managed) = &self.managed {
                    return managed.resume(&self.directory, lookup.job_id).await;
                }
                return self.result(lookup.job_id).await;
            }
            _ => return Err("Unknown media tool."),
        };
        let request = match kind {
            Kind::Image => {
                let id = JobId::new().to_string();
                let body = comfy::request(&id, args, self.alternate.as_deref())?;
                Request::Image { id, body }
            }
            Kind::Music => Request::Music(ace::request(args)?),
        };
        if let Some(managed) = &self.managed {
            if kind != managed.kind {
                return Err("This media service is disabled.");
            }
            return managed.submit(&self.directory, request).await;
        }
        submit(&self.directory, self.service(kind)?, request, JobId::new()).await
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
        collect(&self.directory, service, id, &job).await
    }
}

// Prepare and validate the entire request before starting a local service.
enum Request {
    Image { id: String, body: Value },
    Music(Value),
}

async fn submit(
    dir: &std::path::Path,
    service: &Service,
    request: Request,
    id: JobId,
) -> Result<Vec<Value>> {
    // Only the explicit create tools submit work. A slow poll, dropped
    // connection or daemon restart must never create a second job.
    let (kind, remote) = timeout(Duration::from_secs(35), async {
        match request {
            Request::Image { id, body } => (Kind::Image, comfy::start(service, id, body).await),
            Request::Music(body) => (Kind::Music, ace::start(service, body).await),
        }
    })
    .await
    .map_err(|_| UNCONFIRMED)?;
    let remote = remote?;
    let job = Job {
        kind,
        port: service.port,
        remote,
    };
    files::record(dir, id, &job)?;
    Ok(pending(id))
}

async fn collect(
    dir: &std::path::Path,
    service: &Service,
    id: JobId,
    job: &Job,
) -> Result<Vec<Value>> {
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
            return files::save(dir, id, job.kind, &bytes);
        }
        if Instant::now() >= until {
            return Ok(pending(id));
        }
        sleep(Duration::from_secs(2)).await;
    }
}

fn pending(id: JobId) -> Vec<Value> {
    let receipt = json!({"job_id":id,"status":"pending","next":"Call media_result with this job_id. Do not submit again."});
    vec![json!({"type":"text","text":receipt.to_string()})]
}
