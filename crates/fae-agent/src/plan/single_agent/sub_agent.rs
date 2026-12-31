use super::SingleAgentSource;
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubAgentMode {
    #[default]
    Sync,
    Async,
}

impl<'de> Deserialize<'de> for SubAgentMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Option::<String>::deserialize(deserializer)?.as_deref() {
            None | Some("" | "sync") => Ok(Self::Sync),
            Some("async") => Ok(Self::Async),
            Some(mode) => Err(serde::de::Error::unknown_variant(mode, &["sync", "async"])),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SubAgentConfig {
    Local {
        id: String,
    },
    Cloud {
        id: String,
        addr: String,
        #[serde(default)]
        token: CloudToken,
        desc: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delegation: Option<CloudDelegationConfig>,
    },
}

impl SubAgentConfig {
    pub fn id(&self) -> &str {
        match self {
            Self::Local { id } | Self::Cloud { id, .. } => id,
        }
    }

    pub fn local(id: impl Into<String>) -> Self {
        Self::Local { id: id.into() }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CloudToken(String);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloudDelegationConfig {
    pub service_id: String,
    pub token: CloudToken,
}

impl CloudDelegationConfig {
    pub fn token(&self) -> anyhow::Result<&str> {
        crate::plugin::validate_definition_id(&self.service_id)?;
        let token = &self.token.0;
        anyhow::ensure!(
            !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic()),
            "Cloud delegation requires a nonempty service token"
        );
        Ok(token)
    }
}

impl From<String> for CloudToken {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl std::fmt::Debug for CloudToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

pub(super) fn deserialize_sub_agents<'de, D>(
    deserializer: D,
) -> Result<Vec<SubAgentConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Entry {
        Structured(SubAgentConfig),
        Legacy(String),
    }

    Ok(Vec::<Entry>::deserialize(deserializer)?
        .into_iter()
        .map(|entry| match entry {
            Entry::Structured(config) => config,
            Entry::Legacy(id) => SubAgentConfig::local(id),
        })
        .collect())
}

#[derive(Debug, Clone)]
pub(in crate::plan) enum SubAgentRoute {
    Local(SingleAgentSource),
    Cloud(CloudSubAgent),
}

#[derive(Debug, Clone)]
pub struct CloudSubAgent {
    pub addr: String,
    pub workspace: Option<String>,
    token: CloudToken,
    pub delegation: Option<CloudDelegationConfig>,
}

impl CloudSubAgent {
    pub(super) fn new(
        addr: &str,
        token: &CloudToken,
        workspace: Option<&str>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            addr: crate::protocol::websocket_origin(addr)?,
            workspace: workspace
                .filter(|path| !path.trim().is_empty())
                .map(str::to_owned),
            token: token.clone(),
            delegation: None,
        })
    }

    pub fn token(&self) -> anyhow::Result<String> {
        self.resolve_token(|| std::env::var_os("FAE_TUI_TOKEN"))
    }

    fn resolve_token(
        &self,
        env: impl FnOnce() -> Option<std::ffi::OsString>,
    ) -> anyhow::Result<String> {
        let (value, source) = if self.token.0.is_empty() {
            (
                env().and_then(|v| v.into_string().ok()).unwrap_or_default(),
                "FAE_TUI_TOKEN",
            )
        } else {
            (self.token.0.clone(), "cloud sub-agent token")
        };
        anyhow::ensure!(
            !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_graphic()),
            "{source} must contain a nonempty token of visible ASCII characters"
        );
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_token_precedence_and_validation() {
        let addr = "ws://localhost:80";
        let fixed = CloudSubAgent::new(addr, &CloudToken("configured".into()), None).unwrap();
        assert_eq!(
            fixed.resolve_token(|| panic!("no env lookup")).unwrap(),
            "configured"
        );
        assert!(!format!("{fixed:?}").contains("configured"));
        let fallback = CloudSubAgent::new(addr, &CloudToken::default(), None).unwrap();
        assert_eq!(
            fallback.resolve_token(|| Some("env-value".into())).unwrap(),
            "env-value"
        );
        assert!(fallback.resolve_token(|| None).is_err());
        assert!(
            fallback
                .resolve_token(|| Some("invalid token".into()))
                .is_err()
        );
    }
}
