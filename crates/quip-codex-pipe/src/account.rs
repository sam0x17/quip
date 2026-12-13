//! `account/read` and `modelProvider/list`, parsed through allowlists
//! (CP §3.1). Fields outside them are skipped while parsing, so they are
//! never held: the account's email, workspace name, user id and routing, and
//! a provider's region, profile, project and credential file.

use std::fmt;

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::error::Error;

/// What `account/read` says about the login: its type and its plan, nothing
/// else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountSummary {
    pub kind: AccountKind,
    /// The plan's label, such as `plus` or `pro`, for ChatGPT logins. A label
    /// that isn't a short lowercase identifier reads as `unknown`.
    pub plan_type: Option<String>,
}

/// The account's `type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountKind {
    ApiKey,
    Chatgpt,
    AmazonBedrock,
    Gcp,
    /// A type this version doesn't know.
    Unknown,
}

impl AccountKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::ApiKey => "apiKey",
            Self::Chatgpt => "chatgpt",
            Self::AmazonBedrock => "amazonBedrock",
            Self::Gcp => "gcp",
            Self::Unknown => "unknown",
        }
    }
}

impl AccountSummary {
    /// Parses `account/read`'s result. `None` when Codex has no login.
    pub(crate) fn parse(result: &RawValue) -> Result<Option<Self>, Error> {
        #[derive(Deserialize)]
        struct Response {
            #[serde(default)]
            account: Option<Account>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Account {
            #[serde(rename = "type")]
            kind: Label,
            #[serde(default)]
            plan_type: Option<Label>,
        }
        let response: Response = serde_json::from_str(result.get())
            .map_err(|error| Error::malformed("account/read", &error))?;
        Ok(response.account.map(|account| Self {
            kind: match account.kind.0.as_deref() {
                Some("apiKey") => AccountKind::ApiKey,
                Some("chatgpt") => AccountKind::Chatgpt,
                Some("amazonBedrock") => AccountKind::AmazonBedrock,
                Some("gcp") => AccountKind::Gcp,
                _ => AccountKind::Unknown,
            },
            plan_type: account
                .plan_type
                .map(|plan| plan.0.unwrap_or_else(|| "unknown".to_owned())),
        }))
    }
}

/// A label kept only when it is a short identifier: anything else becomes
/// `None`, without being copied.
struct Label(Option<String>);

impl<'de> Deserialize<'de> for Label {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = Label;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a label")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Label, E> {
                let short = !value.is_empty() && value.len() <= 48;
                let identifier = value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
                Ok(Label((short && identifier).then(|| value.to_owned())))
            }
        }
        deserializer.deserialize_str(Visitor)
    }
}

/// `modelProvider/list`: the daemon's providers and its default.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderList {
    pub default_provider_id: String,
    pub providers: Vec<ProviderSummary>,
}

impl ProviderList {
    pub fn get(&self, id: &str) -> Option<&ProviderSummary> {
        self.providers.iter().find(|provider| provider.id == id)
    }

    pub(crate) fn parse(result: &RawValue) -> Result<Self, Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Response {
            data: Vec<Provider>,
            default_provider_id: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Provider {
            id: String,
            name: String,
            #[serde(default)]
            base_url: Option<String>,
            settings: Settings,
        }
        #[derive(Deserialize)]
        struct Settings {
            #[serde(rename = "type")]
            kind: String,
            #[serde(default)]
            auth: Option<Auth>,
        }
        #[derive(Deserialize)]
        struct Auth {
            mode: String,
            #[serde(default, rename = "envKey")]
            env_key: Option<String>,
        }
        let response: Response = serde_json::from_str(result.get())
            .map_err(|error| Error::malformed("modelProvider/list", &error))?;
        let providers = response
            .data
            .into_iter()
            .map(|provider| ProviderSummary {
                id: provider.id,
                name: provider.name,
                base_url: provider.base_url,
                kind: match provider.settings.kind.as_str() {
                    "openai" => ProviderKind::OpenAi,
                    "customGateway" => ProviderKind::CustomGateway {
                        auth: match provider.settings.auth {
                            Some(Auth { mode, env_key }) => match mode.as_str() {
                                "none" => GatewayAuth::None,
                                "environmentVariable" => match env_key {
                                    Some(env_key) => GatewayAuth::EnvironmentVariable { env_key },
                                    None => GatewayAuth::Unknown,
                                },
                                "externallyConfigured" => {
                                    GatewayAuth::ExternallyConfigured { env_key }
                                }
                                _ => GatewayAuth::Unknown,
                            },
                            None => GatewayAuth::Unknown,
                        },
                    },
                    "bedrock" => ProviderKind::Bedrock,
                    "gcp" => ProviderKind::Gcp,
                    _ => ProviderKind::Unknown,
                },
            })
            .collect();
        Ok(Self {
            default_provider_id: response.default_provider_id,
            providers,
        })
    }
}

/// One provider. `Debug` hides the base URL, as Codex's does.
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderSummary {
    pub id: String,
    pub name: String,
    /// `None` when the endpoint is absent, or when Codex won't display it.
    pub base_url: Option<String>,
    pub kind: ProviderKind,
}

impl fmt::Debug for ProviderSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderSummary")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("base_url", &self.base_url.as_ref().map(|_| "[redacted]"))
            .field("kind", &self.kind)
            .finish()
    }
}

/// The provider's settings type: the built-in OpenAI provider, which a
/// ChatGPT login uses and whose retries can't be turned off per thread, or
/// a custom one (CP §4.3, §11.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderKind {
    OpenAi,
    CustomGateway { auth: GatewayAuth },
    Bedrock,
    Gcp,
    Unknown,
}

/// How a custom provider authenticates. `env_key` is a variable's name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GatewayAuth {
    None,
    EnvironmentVariable { env_key: String },
    ExternallyConfigured { env_key: Option<String> },
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(text: &str) -> Box<RawValue> {
        RawValue::from_string(text.to_owned()).unwrap()
    }

    #[test]
    fn plan_labels_are_kept_only_as_identifiers() {
        let parsed = AccountSummary::parse(&raw(
            r#"{"account":{"type":"chatgpt","planType":"self_serve_business_prolite"}}"#,
        ))
        .unwrap()
        .unwrap();
        assert_eq!(
            parsed.plan_type.as_deref(),
            Some("self_serve_business_prolite")
        );
        let odd = AccountSummary::parse(&raw(
            r#"{"account":{"type":"some new type","planType":"Not a label"}}"#,
        ))
        .unwrap()
        .unwrap();
        assert_eq!(odd.kind, AccountKind::Unknown);
        assert_eq!(odd.plan_type.as_deref(), Some("unknown"));
        assert_eq!(
            AccountSummary::parse(&raw(r#"{"account":null,"requiresOpenaiAuth":true}"#)).unwrap(),
            None
        );
    }

    #[test]
    fn provider_kinds_keep_only_their_auth_mode() {
        let list = ProviderList::parse(&raw(
            r#"{"data":[
                {"id":"openai","name":"OpenAI","canEdit":false,"baseUrl":null,"settings":{"type":"openai"}},
                {"id":"gw","name":"Gateway","canEdit":true,"baseUrl":"https://gw.example/v1","settings":{"type":"customGateway","auth":{"mode":"environmentVariable","envKey":"GW_KEY"}}},
                {"id":"amazon-bedrock","name":"Bedrock","canEdit":true,"baseUrl":null,"settings":{"type":"bedrock","profile":"p","region":"r"}},
                {"id":"x","name":"X","canEdit":true,"baseUrl":null,"settings":{"type":"somethingNew"}}
            ],"defaultProviderId":"gw","canChangeDefault":true}"#,
        ))
        .unwrap();
        assert_eq!(list.default_provider_id, "gw");
        assert_eq!(list.get("openai").unwrap().kind, ProviderKind::OpenAi);
        assert_eq!(
            list.get("gw").unwrap().kind,
            ProviderKind::CustomGateway {
                auth: GatewayAuth::EnvironmentVariable {
                    env_key: "GW_KEY".into()
                }
            }
        );
        assert_eq!(
            list.get("amazon-bedrock").unwrap().kind,
            ProviderKind::Bedrock
        );
        assert_eq!(list.get("x").unwrap().kind, ProviderKind::Unknown);
        let debug = format!("{list:?}");
        assert!(!debug.contains("gw.example"), "{debug}");
        assert!(!debug.contains("region"), "{debug}");
    }
}
