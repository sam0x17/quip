//! The rows a chat lists (EP §6.1): its local models, then the rows of
//! each enabled provider. The daemon's chat view, the CLI's model flags,
//! `--list-models` and the doctor's reserved-id notices apply these rules,
//! so they agree on which rows a chat has.

use super::{CLAUDE_PREFIX, codex::CODEX_PREFIX};
use quip_types::ChatModel;

/// Which providers are enabled, that is, listed or unavailable rather than
/// disabled. Each one reserves its id prefix, `claude/` or `codex/`, while
/// it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EnabledProviders {
    pub claude: bool,
    pub codex: bool,
}

impl EnabledProviders {
    /// Whether `id` is under the prefix of an enabled provider.
    pub fn reserves(self, id: &str) -> bool {
        self.claude && id.starts_with(CLAUDE_PREFIX) || self.codex && id.starts_with(CODEX_PREFIX)
    }

    /// The local rows of `models` a chat lists, in their order. A local id
    /// under an enabled provider's prefix is hidden, unless every local id
    /// is: a reserved prefix never hides every local model, since a chat's
    /// default must stay a local one.
    pub fn listed_local(self, models: &[ChatModel]) -> impl Iterator<Item = &ChatModel> {
        let hide = !models.iter().all(|model| self.reserves(&model.id));
        models
            .iter()
            .filter(move |model| !(hide && self.reserves(&model.id)))
    }
}

/// `local`, the rows [`EnabledProviders::listed_local`] kept, followed by
/// the provider rows of `external` whose id no local row has: one id, one
/// route, and that is the local one.
pub fn with_provider_rows(
    mut local: Vec<ChatModel>,
    external: impl IntoIterator<Item = ChatModel>,
) -> Vec<ChatModel> {
    let kept = local.len();
    for row in external {
        if !local[..kept].iter().any(|model| model.id == row.id) {
            local.push(row);
        }
    }
    local
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str) -> ChatModel {
        ChatModel {
            id: id.into(),
            name: id.into(),
            ..ChatModel::default()
        }
    }

    fn ids(models: &[ChatModel]) -> Vec<&str> {
        models.iter().map(|model| model.id.as_str()).collect()
    }

    fn listed(enabled: EnabledProviders, local: &[&str]) -> Vec<String> {
        let local: Vec<ChatModel> = local.iter().map(|id| row(id)).collect();
        enabled
            .listed_local(&local)
            .map(|model| model.id.clone())
            .collect()
    }

    #[test]
    fn an_enabled_provider_hides_its_prefix_unless_every_local_id_has_one() {
        let both = EnabledProviders {
            claude: true,
            codex: true,
        };
        let claude = EnabledProviders {
            claude: true,
            codex: false,
        };
        assert_eq!(
            listed(both, &["claude/local", "qwen", "codex/local"]),
            ["qwen"]
        );
        // Every local id reserved: all of them stay, across both prefixes.
        assert_eq!(
            listed(both, &["claude/local", "codex/local"]),
            ["claude/local", "codex/local"]
        );
        assert_eq!(listed(claude, &["claude/local"]), ["claude/local"]);
        // `codex/` is not reserved while Codex is disabled, so it decides.
        assert_eq!(
            listed(claude, &["claude/local", "codex/local"]),
            ["codex/local"]
        );
        // Nothing enabled reserves nothing.
        assert_eq!(
            listed(EnabledProviders::default(), &["claude/local", "codex/x"]),
            ["claude/local", "codex/x"]
        );
        assert!(listed(both, &[]).is_empty());
    }

    #[test]
    fn a_local_row_hides_a_provider_row_with_its_id() {
        let models = with_provider_rows(
            vec![row("claude/opus"), row("qwen")],
            [row("claude/opus"), row("claude/sonnet"), row("codex/gpt")],
        );
        assert_eq!(
            ids(&models),
            ["claude/opus", "qwen", "claude/sonnet", "codex/gpt"]
        );
        assert_eq!(
            ids(&with_provider_rows(Vec::new(), [row("codex/gpt")])),
            ["codex/gpt"]
        );
    }
}
