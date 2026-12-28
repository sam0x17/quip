//! Local Z-Image-Turbo generation with the built-in ComfyUI nodes.

use super::{MAX_PNG, Result, Service};
use quip_types::JobId;
use serde::Deserialize;
use serde_json::{Value, json};

const REGULAR: &str = "qwen_3_4b.safetensors";
const MAX_PROMPT: usize = 1024;
const MIN_SIDE: u16 = 512;
const MAX_SIDE: u16 = 1536;
const STEP: u16 = 16;

fn default_side() -> u16 {
    1024
}

fn random_seed() -> u32 {
    JobId::new().0.as_u128() as u32
}

pub(super) fn tool(allow_alternate: bool) -> Value {
    let side = json!({
        "type": "integer", "minimum": MIN_SIDE, "maximum": MAX_SIDE,
        "multipleOf": STEP, "default": default_side()
    });
    let mut properties = json!({
        "prompt": {"type": "string", "minLength": 1, "maxLength": MAX_PROMPT},
        "seed": {"type": "integer", "minimum": 0, "maximum": u32::MAX},
        "width": side, "height": side
    });
    if allow_alternate {
        properties["variant"] = json!({
            "type": "string", "enum": ["regular", "abliterated"], "default": "regular",
            "description": "Choose the regular or abliterated text encoder."
        });
    }
    json!({
        "name": "generate_image",
        "description": "Generate a local image. Use media_result with the returned job ID.",
        "inputSchema": {
            "type": "object", "properties": properties, "required": ["prompt"],
            "additionalProperties": false
        }
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    prompt: String,
    #[serde(default = "random_seed")]
    seed: u32,
    #[serde(default = "default_side")]
    width: u16,
    #[serde(default = "default_side")]
    height: u16,
    variant: Option<String>,
}

fn request(id: &str, arguments: Value, alternate_encoder: Option<&str>) -> Result<Value> {
    if !arguments.is_object() || arguments.get("variant").is_some_and(Value::is_null) {
        return Err("Invalid image arguments.");
    }
    let input: Input = serde_json::from_value(arguments).map_err(|_| "Invalid image arguments.")?;
    let encoder = match (input.variant.as_deref(), alternate_encoder) {
        (None, _) | (Some("regular"), Some(_)) => REGULAR,
        (Some("abliterated"), Some(name)) => name,
        _ => return Err("Unavailable image variant."),
    };
    // ComfyUI treats embedding directives as local file references.
    if input.prompt.trim().is_empty()
        || input.prompt.chars().count() > MAX_PROMPT
        || input.prompt.contains("embedding:")
    {
        return Err("Use a plain image prompt of 1 to 1024 characters.");
    }
    for side in [input.width, input.height] {
        if !(MIN_SIDE..=MAX_SIDE).contains(&side) || !side.is_multiple_of(STEP) {
            return Err("Use image dimensions from 512 to 1536 in multiples of 16.");
        }
    }

    // Follow Comfy-Org/workflow_templates benchmarks/image_z_image_turbo.json.
    Ok(json!({
        "prompt_id": id,
        "prompt": {
            "1": {"class_type": "UNETLoader", "inputs": {
                "unet_name": "z_image_turbo_bf16.safetensors", "weight_dtype": "default"
            }},
            "2": {"class_type": "CLIPLoader", "inputs": {
                "clip_name": encoder, "type": "lumina2", "device": "default"
            }},
            "3": {"class_type": "VAELoader", "inputs": {"vae_name": "ae.safetensors"}},
            "4": {"class_type": "CLIPTextEncode", "inputs": {
                "clip": ["2", 0], "text": input.prompt
            }},
            "5": {"class_type": "ConditioningZeroOut", "inputs": {"conditioning": ["4", 0]}},
            "6": {"class_type": "EmptySD3LatentImage", "inputs": {
                "width": input.width, "height": input.height, "batch_size": 1
            }},
            "7": {"class_type": "ModelSamplingAuraFlow", "inputs": {
                "model": ["1", 0], "shift": 3, "sampling": "flow"
            }},
            "8": {"class_type": "KSampler", "inputs": {
                "model": ["7", 0], "positive": ["4", 0], "negative": ["5", 0],
                "latent_image": ["6", 0], "seed": input.seed, "steps": 8, "cfg": 1,
                "sampler_name": "res_multistep", "scheduler": "simple", "denoise": 1
            }},
            "9": {"class_type": "SaveImage", "inputs": {
                "images": ["10", 0], "filename_prefix": format!("quip-{id}")
            }},
            "10": {"class_type": "VAEDecode", "inputs": {"samples": ["8", 0], "vae": ["3", 0]}}
        }
    }))
}

pub(super) async fn start(
    service: &Service,
    arguments: Value,
    alternate_encoder: Option<&str>,
) -> Result<String> {
    let id = JobId::new().to_string();
    let body = request(&id, arguments, alternate_encoder)?;
    let reply = service.post("/prompt", body).await?;
    if reply["prompt_id"] != id || reply.get("error").is_some() || reply["node_errors"] != json!({})
    {
        return Err(super::UNCONFIRMED);
    }
    Ok(id)
}

fn history_path(id: &str) -> Result<String> {
    if !id.parse::<JobId>().is_ok_and(|job| job.to_string() == id) {
        return Err("Invalid image job ID.");
    }
    Ok(format!("/history/{id}"))
}

fn output(history: &Value, id: &str) -> Result<Option<String>> {
    // ComfyUI adds the history entry only when execution finishes.
    if history
        .as_object()
        .is_some_and(|entries| entries.is_empty())
    {
        return Ok(None);
    }
    let job = &history[id];
    let status = &job["status"];
    if status["status_str"] != "success" || status["completed"] != true {
        return Err("ComfyUI image generation failed.");
    }
    let Some([image]) = job["outputs"]["9"]["images"].as_array().map(Vec::as_slice) else {
        return Err("Expected one saved image from ComfyUI.");
    };
    // A fresh prefix and batch size one give a single predictable filename.
    let filename = format!("quip-{id}_00001_.png");
    if image["type"] != "output" || image["subfolder"] != "" || image["filename"] != filename {
        return Err("Unexpected image output from ComfyUI.");
    }
    Ok(Some(filename))
}

pub(super) async fn result(service: &Service, id: &str) -> Result<Option<Vec<u8>>> {
    let history = service.get(&history_path(id)?).await?;
    let Some(filename) = output(&history, id)? else {
        // Empty history also follows a service restart or removal. Confirm
        // this particular job still exists before asking the chat to wait.
        let job = service.get(&format!("/api/jobs/{id}")).await.map_err(
            |_| "ComfyUI could not confirm this job. Check the service before submitting again.",
        )?;
        if job["id"] != id {
            return Err("ComfyUI returned an unexpected job ID.");
        }
        return match job["status"].as_str() {
            // A job can finish between the history and queue reads.
            Some("pending" | "in_progress" | "completed") => Ok(None),
            _ => Err("ComfyUI stopped or failed to generate the image."),
        };
    };
    let query = [("filename", filename.as_str()), ("type", "output")];
    service.download("/view", &query, MAX_PNG).await.map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "01234567-89ab-7def-8123-456789abcdef";

    #[test]
    fn alternate_encoder_requires_configuration_and_explicit_selection() -> Result<()> {
        let alternate = Some("alternate.safetensors");
        let args = json!({"prompt":"forest", "variant":"abliterated"});
        assert!(
            tool(false)["inputSchema"]["properties"]
                .get("variant")
                .is_none()
        );
        assert_eq!(
            tool(true)["inputSchema"]["properties"]["variant"]["enum"],
            json!(["regular", "abliterated"])
        );
        assert!(request(ID, args.clone(), None).is_err());
        let selected = request(ID, args, alternate)?;
        assert_eq!(
            selected["prompt"]["2"]["inputs"]["clip_name"],
            "alternate.safetensors"
        );
        let default = request(ID, json!({"prompt":"forest"}), alternate)?;
        assert_eq!(default["prompt"]["2"]["inputs"]["clip_name"], REGULAR);
        assert_eq!(default["prompt"]["6"]["inputs"]["width"], 1024);
        Ok(())
    }

    #[test]
    fn graph_binds_the_single_output_to_the_prompt_id() -> Result<()> {
        let args = json!({"prompt":"forest", "width":512, "height":1536, "seed":0});
        let body = request(ID, args, None)?;
        assert_eq!(body["prompt_id"], ID);
        let graph = &body["prompt"];
        assert_eq!(graph["4"]["inputs"]["text"], "forest");
        assert_eq!(
            graph["6"]["inputs"],
            json!({"width":512, "height":1536, "batch_size":1})
        );
        assert_eq!(graph["8"]["inputs"]["seed"], 0);
        assert_eq!(graph["9"]["class_type"], "SaveImage");
        assert_eq!(
            graph["9"]["inputs"]["filename_prefix"],
            format!("quip-{ID}")
        );
        Ok(())
    }

    #[test]
    fn rejects_bad_dimensions_and_graph_overrides() {
        for args in [
            json!(["forest"]),
            json!({"prompt":"  "}),
            json!({"prompt":"a".repeat(MAX_PROMPT + 1)}),
            json!({"prompt":"embedding:extra"}),
            json!({"prompt":"forest", "width":513}),
            json!({"prompt":"forest", "height":1552}),
            json!({"prompt":"forest", "width":496}),
            json!({"prompt":"forest", "seed":-1}),
            json!({"prompt":"forest", "variant":"extra.safetensors"}),
            json!({"prompt":"forest", "filename_prefix":"other"}),
        ] {
            assert!(request(ID, args, Some("alternate.safetensors")).is_err());
        }
    }

    #[test]
    fn history_requires_a_successful_matching_save() -> Result<()> {
        assert_eq!(history_path(ID)?, format!("/history/{ID}"));
        assert!(history_path("../output").is_err());
        assert_eq!(output(&json!({}), ID)?, None);
        let filename = format!("quip-{ID}_00001_.png");
        let image = json!({"type":"output", "subfolder":"", "filename":filename});
        let mut history = json!({(ID): {
            "status": {"status_str":"success", "completed":true},
            "outputs": {"9":{"images":[image]}}
        }});
        assert_eq!(output(&history, ID)?, Some(filename));
        assert!(output(&history, "different").is_err());
        history[ID]["status"] = json!({"status_str":"error", "completed":false});
        assert!(output(&history, ID).is_err());
        Ok(())
    }

    #[test]
    fn ignores_other_nodes_and_rejects_unexpected_files() {
        let image = json!({
            "type":"output", "subfolder":"", "filename":format!("quip-{ID}_00001_.png")
        });
        let mut history = json!({(ID): {
            "status": {"status_str":"success", "completed":true},
            "outputs": {"10":{"images":[image]}}
        }});
        assert!(output(&history, ID).is_err());
        for (key, value) in [
            ("subfolder", ".."),
            ("filename", "other.png"),
            ("type", "input"),
        ] {
            let mut changed = image.clone();
            changed[key] = json!(value);
            history[ID]["outputs"]["9"] = json!({"images":[changed]});
            assert!(output(&history, ID).is_err());
        }
    }
}
