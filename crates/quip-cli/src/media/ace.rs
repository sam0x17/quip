//! Local ACE Music v1 Flash via the 0.4.2 session API.

use super::{MAX_FLAC, Result, Service};
use serde::Deserialize;
use serde_json::{Value, json};

// Flash truncates its assembled prompt, including headings, at 4096 characters.
const MAX_TEXT: usize = 4096 - "# Caption\n\n\n# Lyric\n[Instrumental]\n".len();
const MAX_SECONDS: u16 = 600;
const LOCAL_FLASH: &str = "Use a dedicated local ACE Music 0.4.2 service with --model flash";
const INVALID_JOB: &str = "Invalid ACE Music session";

pub(super) fn tool() -> Value {
    json!({
        "name": "generate_music",
        "description": "Local ACE Music v1 Flash (https://acemusic.ai). No remote or paid models. Use media_result with the returned job ID.",
        "inputSchema": {
            "type": "object",
            "required": ["caption"],
            "additionalProperties": false,
            "properties": {
                "caption": {
                    "type": "string", "minLength": 1, "maxLength": MAX_TEXT,
                    "description": format!("Describe the sound. Up to {MAX_TEXT} characters including lyrics.")
                },
                "lyrics": {
                    "type": "string", "maxLength": MAX_TEXT,
                    "description": "Omit for an instrumental."
                },
                "duration": {
                    "type": "integer", "minimum": 1, "maximum": MAX_SECONDS,
                    "default": default_duration(), "description": "Target length in seconds."
                },
                "seed": {"type": "integer", "minimum": 0, "maximum": u32::MAX}
            }
        }
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Song {
    caption: String,
    #[serde(default)]
    lyrics: String,
    #[serde(default = "default_duration")]
    duration: u16,
    seed: Option<u32>,
}

fn default_duration() -> u16 {
    30
}

fn request(arguments: Value) -> Result<Value> {
    if !arguments.is_object() || arguments.get("seed").is_some_and(Value::is_null) {
        return Err("Invalid music arguments");
    }
    let song: Song = serde_json::from_value(arguments).map_err(|_| "Invalid music arguments")?;
    if song
        .caption
        .chars()
        .all(|c| c.is_whitespace() || c == '\u{feff}')
    {
        return Err("Describe the music in caption");
    }
    if song.caption.chars().count() + song.lyrics.chars().count() > MAX_TEXT {
        return Err("Shorten the music caption or lyrics");
    }
    if !(1..=MAX_SECONDS).contains(&song.duration) {
        return Err("Music duration must be 1 to 600 whole seconds");
    }
    // The online backend in this release rejects max_duration before ordering.
    // Always include the cap, even when using the default target duration.
    let mut body = json!({
        "caption": song.caption, "lyrics": song.lyrics, "duration": song.duration,
        "max_duration": song.duration, "music": true, "abc": false
    });
    if let Some(seed) = song.seed {
        body["seed"] = json!(seed);
    }
    Ok(body)
}

fn local(value: &Value) -> bool {
    value.get("model").is_none_or(|model| model == "flash")
        && ["api_model", "api-model", "commands"]
            .into_iter()
            .all(|key| value.get(key).is_none())
        && ["online", "billed", "paid"]
            .into_iter()
            .all(|key| matches!(value.get(key), None | Some(Value::Bool(false))))
}

fn check_flash(config: &Value, info: &Value) -> Result<()> {
    if config["model"] != "flash" || !local(config) || !local(info) {
        return Err(LOCAL_FLASH);
    }
    if info["readiness"] != "ready" {
        return Err("ACE Music is not ready");
    }
    if !matches!(
        info["lm_backend"].as_str(),
        Some("mlx" | "vllm" | "transformers" | "nanovllm" | "cpp")
    ) || !matches!(
        info["audio_backend"].as_str(),
        Some("mlx" | "pytorch" | "cpp")
    ) || info["audio_device"] == "online"
        || config["lm-backend"] != info["lm_backend"]
        || config["backend"] != info["audio_backend"]
    {
        return Err(LOCAL_FLASH);
    }
    Ok(())
}

fn session_id(id: &str) -> Result<&str> {
    if id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(id)
    } else {
        Err(INVALID_JOB)
    }
}

fn complete(session: &Value, id: &str) -> Result<bool> {
    if session["id"] != id || !local(session) || !local(&session["options"]) {
        return Err(INVALID_JOB);
    }
    match session["status"].as_str() {
        Some("created" | "queued" | "running") => Ok(false),
        Some("complete") => Ok(true),
        Some("failed") => Err("ACE Music generation failed"),
        Some("paused" | "pausing" | "stopped") => Err("ACE Music generation was paused or stopped"),
        _ => Err(INVALID_JOB),
    }
}

fn submitted(session: &Value) -> Result<String> {
    let id = session_id(session["id"].as_str().ok_or(INVALID_JOB)?)?;
    if session["batch"] != json!([id]) {
        return Err(INVALID_JOB);
    }
    complete(session, id)?;
    Ok(id.to_owned())
}

pub(super) async fn start(service: &Service, arguments: Value) -> Result<String> {
    let body = request(arguments)?;
    let identity = service.get("/api/identity").await?;
    if identity["service"] != "acemusic" || identity["version"] != "0.4.2" || !local(&identity) {
        return Err(LOCAL_FLASH);
    }
    let config = service.get("/api/service/config").await?;
    let info = service.get("/api/info").await?;
    check_flash(&config, &info)?;
    submitted(&service.post("/api/sessions", body).await?).map_err(|reason| match reason {
        INVALID_JOB => super::UNCONFIRMED,
        _ => reason,
    })
}

pub(super) async fn result(service: &Service, id: &str) -> Result<Option<Vec<u8>>> {
    let path = format!("/api/sessions/{}", session_id(id)?);
    if !complete(&service.get(&path).await?, id)? {
        return Ok(None);
    }
    service
        .download(&format!("{path}/flac"), &[], MAX_FLAC)
        .await
        .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_bounded_instrumental_by_default() {
        let music = tool();
        let schema = &music["inputSchema"];
        assert_eq!(schema["required"], json!(["caption"]));
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["properties"]["duration"]["default"], 30);
        assert_eq!(
            request(json!({"caption": "Bossa nova"})),
            Ok(json!({
                "caption": "Bossa nova", "lyrics": "", "duration": 30,
                "max_duration": 30, "music": true, "abc": false
            }))
        );
        let lyrics = "風".repeat(MAX_TEXT - 1);
        assert_eq!(
            request(json!({"caption": "歌", "lyrics": lyrics, "duration": 600, "seed": 0})),
            Ok(json!({
                "caption": "歌", "lyrics": lyrics, "duration": 600, "max_duration": 600,
                "music": true, "abc": false, "seed": 0
            }))
        );
    }

    #[test]
    fn invalid_or_extra_arguments_are_rejected() {
        for args in [
            json!(["folk", "", 3, 42]),
            json!({"caption": " \n "}),
            json!({"caption": "jazz", "lyrics": "a".repeat(MAX_TEXT)}),
            json!({"caption": "folk", "duration": 0}),
            json!({"caption": "folk", "duration": 1.5}),
            json!({"caption": "folk", "duration": 601}),
            json!({"caption": "folk", "seed": -1}),
            json!({"caption": "folk", "seed": null}),
            json!({"caption": "folk", "paid": true}),
            json!({"caption": "folk", "batch": 2}),
        ] {
            assert!(request(args).is_err());
        }
    }

    #[test]
    fn require_explicit_flash_and_consistent_local_backends() {
        let config = json!({"model": "flash", "lm-backend": "vllm", "backend": "pytorch"});
        let info = json!({"readiness": "ready", "lm_backend": "vllm", "audio_backend": "pytorch"});
        assert_eq!(check_flash(&config, &info), Ok(()));
        let mut implicit = config.clone();
        implicit["model"] = Value::Null;
        assert!(check_flash(&implicit, &info).is_err());
        for (key, value) in [
            ("model", json!("ace-step-1.5")),
            ("api_model", json!("acemusic1.0")),
            ("online", json!("yes")),
            ("billed", json!(true)),
            ("readiness", json!("cold")),
            ("audio_backend", json!("online")),
            ("lm_backend", json!("mlx")),
        ] {
            let mut invalid = info.clone();
            invalid[key] = value;
            assert!(check_flash(&config, &invalid).is_err());
        }
    }

    #[test]
    fn only_one_matching_completed_session_can_export() {
        let id = "ab0123456789abcdef0123456789abcd";
        let mut session = json!({"id": id, "batch": [id], "status": "queued"});
        assert_eq!(submitted(&session), Ok(id.to_owned()));
        assert_eq!(complete(&session, id), Ok(false));
        session["batch"] = json!([id, id]);
        assert!(submitted(&session).is_err());
        assert!(session_id("../flac").is_err());
        assert!(session_id(&"z".repeat(32)).is_err());
        for status in ["paused", "stopped", "failed", "unknown"] {
            session["status"] = json!(status);
            assert!(complete(&session, id).is_err());
        }
        session["status"] = json!("complete");
        assert!(complete(&session, "other").is_err());
        assert_eq!(complete(&session, id), Ok(true));
        session["options"] = json!({"model": "acemusic-api"});
        assert!(complete(&session, id).is_err());
    }
}
