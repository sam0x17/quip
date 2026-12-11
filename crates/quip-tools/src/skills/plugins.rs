use super::{DiscoveryLimits, SkillError, SkillPaths, files};
use serde::Deserialize;
use std::{collections::BTreeMap, path::PathBuf, sync::atomic::AtomicBool};

pub(super) struct PluginRoot {
    pub plugin: String,
    pub path: PathBuf,
}

#[derive(Default, Deserialize)]
struct Preferences {
    #[serde(default, rename = "enabledPlugins")]
    enabled: BTreeMap<String, bool>,
}

#[derive(Deserialize)]
struct Manifest {
    version: Option<u32>,
    plugins: BTreeMap<String, Vec<serde_json::Value>>,
}

/// Use only the installed registry, never the cache or marketplace directory.
/// As in the earlier install, an absent enable flag means enabled by installation; an
/// explicit false always disables it. Only user-scope installations are global.
pub(super) fn plugin_roots(
    paths: &SkillPaths,
    limits: &DiscoveryLimits,
) -> Result<Vec<PluginRoot>, SkillError> {
    plugin_roots_with_cancellation(paths, limits, &AtomicBool::new(false))
}

pub(super) fn plugin_roots_with_cancellation(
    paths: &SkillPaths,
    limits: &DiscoveryLimits,
    cancellation: &AtomicBool,
) -> Result<Vec<PluginRoot>, SkillError> {
    super::check_cancelled(cancellation)?;
    let manifest_path = paths.claude.join("plugins/installed_plugins.json");
    let manifest = match files::bounded_read(&manifest_path, limits.max_config_bytes) {
        Ok(bytes) => bytes,
        Err(SkillError::Io(std::io::ErrorKind::NotFound)) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let manifest: Manifest = serde_json::from_slice(&manifest)
        .map_err(|_| SkillError::Invalid("invalid Claude plugin registry"))?;
    super::check_cancelled(cancellation)?;
    if !matches!(manifest.version, None | Some(2)) {
        return Err(SkillError::Invalid(
            "unsupported Claude plugin registry version",
        ));
    }
    let preferences =
        match files::bounded_read(&paths.claude.join("settings.json"), limits.max_config_bytes) {
            Ok(bytes) => serde_json::from_slice::<Preferences>(&bytes)
                .map_err(|_| SkillError::Invalid("invalid Claude plugin enable settings"))?,
            Err(SkillError::Io(std::io::ErrorKind::NotFound)) => Preferences::default(),
            Err(error) => return Err(error),
        };
    let mut roots = Vec::new();
    for (plugin, entries) in manifest.plugins {
        super::check_cancelled(cancellation)?;
        if preferences.enabled.get(&plugin) == Some(&false) {
            continue;
        }
        for entry in entries {
            super::check_cancelled(cancellation)?;
            if entry.get("scope").and_then(|value| value.as_str()) != Some("user") {
                continue;
            }
            let Some(install) = entry.get("installPath").and_then(|value| value.as_str()) else {
                continue;
            };
            let path = PathBuf::from(install);
            if !path.is_absolute() {
                return Err(SkillError::Invalid(
                    "Claude plugin install paths must be absolute",
                ));
            }
            if roots.len() >= limits.max_roots {
                return Err(SkillError::Limit("too many installed skill plugin roots"));
            }
            roots.push(PluginRoot {
                plugin: plugin.clone(),
                path: path.join("skills"),
            });
        }
    }
    Ok(roots)
}
