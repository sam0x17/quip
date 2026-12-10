//! Reason codes and the exact guidance text every surface renders.
//!
//! `<…>` marks a substituted label (a path, a profile label or a directory),
//! never a value read from configuration. The external-providers work adds
//! its own codes here; this module holds the ones the non-credential
//! resolvers produce.

/// A reason code and its guidance template.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Guidance {
    pub code: &'static str,
    pub text: &'static str,
}

impl Guidance {
    /// Replaces each `<key>` with its label.
    pub fn render(&self, substitutions: &[(&str, &str)]) -> String {
        let mut text = self.text.to_owned();
        for (key, value) in substitutions {
            text = text.replace(&format!("<{key}>"), value);
        }
        text
    }
}

/// `CODEX_HOME` is set but names no directory.
pub const CODEX_HOME_MISSING: Guidance = Guidance {
    code: "codex.home_missing",
    text: "CODEX_HOME is set to <path>, which doesn't exist.",
};

/// A legacy Codex profile blocks Codex itself, so it blocks every Codex
/// target. Each surface appends its own sentence.
pub const CODEX_LEGACY_PROFILE: Guidance = Guidance {
    code: "codex.legacy_profile",
    text: "<file> sets profile = \"<name>\" (or a [profiles.<name>] table for the selected profile), which Codex 0.175 refuses to start with. Move that profile's settings to <CODEX_HOME>/<name>.config.toml and remove the legacy line.",
};

/// The provider surface's sentence after [`CODEX_LEGACY_PROFILE`].
pub const CODEX_LEGACY_PROFILE_PROVIDER: &str =
    "To use it in Quip, set [providers.codex] profile = \"<name>\".";

/// The interchange export surface's sentence after [`CODEX_LEGACY_PROFILE`].
pub const CODEX_LEGACY_PROFILE_EXPORT: &str =
    "Export again after fixing it; until then `codex resume` would fail too.";

/// Project `.claude/settings*.json` files hold keys Quip does not apply yet.
pub const CLAUDE_PROJECT_SETTINGS_IGNORED: Guidance = Guidance {
    code: "claude.project_settings_ignored",
    text: "Project Claude settings in <dir> are not used by Quip yet",
};

/// A `.codex/config.toml` project layer exists in a folder Codex does not
/// trust, so Codex ignores it too.
pub const CODEX_PROJECT_UNTRUSTED: Guidance = Guidance {
    code: "codex.project_untrusted",
    text: "<file> is ignored because Codex does not trust <dir>",
};

/// Codex configuration Quip cannot read may apply.
pub const CODEX_MANAGED_MAY_APPLY: Guidance = Guidance {
    code: "codex.managed_may_apply",
    text: "managed Codex configuration may apply",
};

/// macOS managed preferences or the managed-settings drop-in folder exist.
/// Quip reads neither.
pub const CLAUDE_MANAGED_MAY_APPLY: Guidance = Guidance {
    code: "claude.managed_may_apply",
    text: "<source> may hold managed Claude Code settings, which Quip can't read",
};

/// `forceLoginMethod` in a settings layer.
pub const CLAUDE_FORCE_LOGIN_METHOD: Guidance = Guidance {
    code: "claude.force_login_method",
    text: "<layer> sets forceLoginMethod = <value>, which limits how Claude Code signs in; Quip uses only the credentials it can read",
};

/// `allowedProviders` in a settings layer.
pub const CLAUDE_ALLOWED_PROVIDERS: Guidance = Guidance {
    code: "claude.allowed_providers",
    text: "<layer> sets allowedProviders = <list>, which Quip doesn't apply yet",
};

/// `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST` is set.
pub const CLAUDE_MANAGED_BY_HOST: Guidance = Guidance {
    code: "claude.managed_by_host",
    text: "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST is set, so provider, credential and model-name settings from Claude settings files are ignored, as Claude Code ignores them",
};

/// A managed `availableModels` does not allow the requested model.
pub const CLAUDE_MODEL_NOT_AVAILABLE: Guidance = Guidance {
    code: "claude.model_not_available",
    text: "<model> is not in availableModels in managed settings, so Quip uses <fallback>",
};

/// `CLAUDE_CODE_DISABLE_1M_CONTEXT` lowered a chat's stored ceiling.
pub const CLAUDE_CONTEXT_LOWERED: Guidance = Guidance {
    code: "claude.context_lowered",
    text: "context lowered to 200K: CLAUDE_CODE_DISABLE_1M_CONTEXT is set",
};

/// A configuration layer could not be parsed and was skipped, as the CLIs
/// skip it.
pub const CONFIG_LAYER_IGNORED: Guidance = Guidance {
    code: "config.layer_ignored",
    text: "<error>; layer ignored.",
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_substitutes_every_occurrence() {
        let text = CODEX_LEGACY_PROFILE.render(&[
            ("file", "~/.codex/config.toml"),
            ("name", "work"),
            ("CODEX_HOME", "~/.codex"),
        ]);
        assert_eq!(
            text,
            "~/.codex/config.toml sets profile = \"work\" (or a [profiles.work] table for the selected profile), which Codex 0.175 refuses to start with. Move that profile's settings to ~/.codex/work.config.toml and remove the legacy line."
        );
        assert_eq!(
            CODEX_HOME_MISSING.render(&[("path", "/x")]),
            "CODEX_HOME is set to /x, which doesn't exist."
        );
    }
}
