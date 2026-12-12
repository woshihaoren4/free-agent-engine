//! Plugin declarations are independent of the optional Python executor.
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

pub mod adapter;
pub mod bridge;
pub mod codec;
pub mod config;
pub mod leases;
pub mod manager;
pub mod provider;
mod routing;
pub use manager::{PluginExecutionBinding, PluginManager, PluginSnapshot};

pub enum PluginValue {
    Json(serde_json::Value),
    Model(crate::ModelResponse),
    Tool(crate::ToolResponse),
}

#[async_trait::async_trait]
pub trait PluginExecutor: std::fmt::Debug + Send + Sync {
    /// Reserve bounded queue space before creating a remote instance.
    /// Invoking the returned action enqueues release without waiting for a reply.
    fn reserve_plan_release(
        &self,
        _request: crate::protocol::WorkerRequestMessage,
    ) -> anyhow::Result<Box<dyn FnOnce() + Send + Sync>> {
        anyhow::bail!("plugin executor does not support deferred Plan release")
    }

    async fn provider_control(
        &self,
        _request: crate::protocol::WorkerRequestMessage,
    ) -> anyhow::Result<serde_json::Value> {
        anyhow::bail!("plugin executor does not support provider lifecycle control")
    }
    async fn provider_with_contexts(
        &self,
        ctx: &crate::Ctx,
        request: crate::protocol::WorkerRequestMessage,
        _read_contexts: Vec<crate::Ctx>,
    ) -> anyhow::Result<serde_json::Value> {
        self.provider(ctx, request).await
    }
    async fn provider(
        &self,
        _ctx: &crate::Ctx,
        _request: crate::protocol::WorkerRequestMessage,
    ) -> anyhow::Result<serde_json::Value> {
        anyhow::bail!("plugin executor does not support providers")
    }
    fn status(&self) -> serde_json::Value {
        serde_json::json!({})
    }
    async fn invoke(
        &self,
        ctx: &crate::Ctx,
        root: &crate::Ctx,
        point: &str,
        method: &str,
        location: Option<&str>,
        selected_members: &[String],
        argument: PluginValue,
    ) -> anyhow::Result<PluginValue>;
}

pub const API_VERSION: &str = "0.2.0";
pub const PLAN_RUNTIME_API_VERSION: &str = "0.3.0";
pub const NAME_ROUTING_API_VERSION: &str = "0.4.0";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimePublicCalls {
    pub exec: Option<String>,
    pub select: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistrationMode {
    Chain,
    #[default]
    Direct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginEngine {
    Py,
    Js,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "point", deny_unknown_fields)]
pub enum PluginMount {
    Plan {
        id: String,
        implementation: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_plan_id: Option<String>,
    },
    Runtime {
        id: String,
        implementation: String,
        task_types: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        public_calls: Option<RuntimePublicCalls>,
    },
    SingleAgentHook {
        implementation: String,
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        agent_id: Option<String>,
    },
    Tools {
        implementation: String,
        name: String,
    },
    Models {
        implementation: String,
        name: String,
    },
}

impl PluginMount {
    pub fn implementation(&self) -> &str {
        match self {
            Self::SingleAgentHook { implementation, .. }
            | Self::Tools { implementation, .. }
            | Self::Plan { implementation, .. }
            | Self::Runtime { implementation, .. }
            | Self::Models { implementation, .. } => implementation,
        }
    }

    pub fn point(&self) -> &'static str {
        match self {
            Self::Plan { .. } => "Plan",
            Self::Runtime { .. } => "Runtime",
            Self::SingleAgentHook { .. } => "SingleAgentHook",
            Self::Tools { .. } => "Tools",
            Self::Models { .. } => "Models",
        }
    }

    pub fn location(&self) -> Option<&str> {
        match self {
            Self::Plan { id, .. } | Self::Runtime { id, .. } => Some(id),
            Self::SingleAgentHook { agent_id, .. } => agent_id.as_deref(),
            Self::Tools { name, .. } | Self::Models { name, .. } => Some(name),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginDeclaration {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default)]
    pub registration_mode: RegistrationMode,
    pub plugin_version: String,
    #[serde(default = "default_api")]
    pub fae_plugin_api_version: String,
    pub description: String,
    #[serde(default)]
    pub engine: Option<PluginEngine>,
    pub mounts: Vec<PluginMount>,
}

fn default_api() -> String {
    API_VERSION.to_owned()
}

pub fn validate_id(id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !id.is_empty()
            && id.len() <= 64
            && id.as_bytes()[0].is_ascii_lowercase()
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
        "invalid plugin ID: expected [a-z][a-z0-9_]{{0,63}}"
    );
    Ok(())
}

impl PluginDeclaration {
    pub(crate) fn read_directory(source: &Path, id: &str) -> anyhow::Result<Self> {
        let bytes = std::fs::read(source.join("plugin.config"))?;
        let raw: serde_json::Value = serde_json::from_slice(&bytes)?;
        if let Some(mounts) = raw["mounts"].as_array() {
            for mount in mounts {
                let point = mount["point"].as_str().unwrap_or_default();
                match point {
                    "ToolsHook" => anyhow::bail!(
                        "plugin {id}: migrate ToolsHook to Tools, replace channel with name and remove channel()"
                    ),
                    "ModelHook" => anyhow::bail!(
                        "plugin {id}: migrate ModelHook to Models, declare name and remove match_model"
                    ),
                    "Tools" | "Models" => anyhow::ensure!(
                        mount["name"].is_string(),
                        "plugin {id}: {point}.name must be a nonempty regex"
                    ),
                    "SingleAgentHook" => anyhow::ensure!(
                        mount
                            .get("agent_id")
                            .is_none_or(serde_json::Value::is_string),
                        "plugin {id}: SingleAgentHook.agent_id must be a nonempty string"
                    ),
                    _ => {}
                }
            }
        }
        serde_json::from_slice::<Self>(&bytes)?.normalize(id, None)
    }

    pub fn normalize(
        mut self,
        id: &str,
        single_file_engine: Option<PluginEngine>,
    ) -> anyhow::Result<Self> {
        validate_id(id)?;
        if let Some(declared_id) = &self.id {
            validate_id(declared_id)?;
            anyhow::ensure!(
                declared_id == id,
                "plugin ID does not match configuration: {id}"
            );
        }
        semver::Version::parse(&self.plugin_version)?;
        anyhow::ensure!(
            self.fae_plugin_api_version == API_VERSION
                || self.fae_plugin_api_version == PLAN_RUNTIME_API_VERSION
                || self.fae_plugin_api_version == NAME_ROUTING_API_VERSION,
            "incompatible plugin API version: {}",
            self.fae_plugin_api_version
        );
        anyhow::ensure!(
            !self.description.trim().is_empty(),
            "description is required"
        );
        anyhow::ensure!(!self.mounts.is_empty(), "mounts must not be empty");
        if let Some(inferred) = single_file_engine {
            anyhow::ensure!(
                self.engine.is_none_or(|engine| engine == inferred),
                "engine does not match source suffix"
            );
            self.engine = Some(inferred);
        }
        let engine = self
            .engine
            .ok_or_else(|| anyhow::anyhow!("directory engine is required"))?;
        anyhow::ensure!(
            engine == PluginEngine::Py || self.registration_mode != RegistrationMode::Chain,
            "chain mode requires the Python engine"
        );
        for mount in &self.mounts {
            match mount {
                PluginMount::Plan {
                    id, next_plan_id, ..
                } => {
                    anyhow::ensure!(
                        self.fae_plugin_api_version != API_VERSION,
                        "Plan mount requires plugin API 0.3.0 or 0.4.0"
                    );
                    anyhow::ensure!(
                        self.registration_mode == RegistrationMode::Chain,
                        "Plan plugins require chain registration"
                    );
                    validate_definition_id(id)?;
                    if let Some(next) = next_plan_id {
                        validate_definition_id(next)?;
                        anyhow::ensure!(next != id, "Plan chain cannot refer to itself");
                    }
                }
                PluginMount::Runtime {
                    id,
                    task_types,
                    public_calls,
                    ..
                } => {
                    anyhow::ensure!(
                        self.fae_plugin_api_version != API_VERSION,
                        "Runtime mount requires plugin API 0.3.0 or 0.4.0"
                    );
                    anyhow::ensure!(
                        engine == PluginEngine::Py,
                        "Runtime plugins require the Python engine"
                    );
                    validate_definition_id(id)?;
                    let types = parse_task_types(task_types)?;
                    if let Some(calls) = public_calls {
                        for name in [&calls.exec, &calls.select].into_iter().flatten() {
                            anyhow::ensure!(
                                types.contains(&crate::TaskType::from_name(name)?),
                                "public operation TaskType is not supported"
                            );
                        }
                    }
                }
                PluginMount::Tools { .. } | PluginMount::Models { .. } => {
                    anyhow::ensure!(
                        self.fae_plugin_api_version == NAME_ROUTING_API_VERSION,
                        "plugin {id}: {} mount requires plugin API 0.4.0",
                        mount.point()
                    );
                }
                _ => {}
            }
            routing::Matcher::compile(id, &self, mount)?;
            let entry = mount.implementation();
            let class = if single_file_engine.is_some() {
                anyhow::ensure!(
                    !entry.contains(':'),
                    "single-file entry must be a class name"
                );
                entry
            } else {
                let (file, class) = entry
                    .split_once(':')
                    .ok_or_else(|| anyhow::anyhow!("directory entry must be file:class"))?;
                let path = Path::new(file);
                anyhow::ensure!(
                    !file.is_empty()
                        && path.components().all(|c| matches!(c, Component::Normal(_))),
                    "implementation path must stay within the plugin directory"
                );
                let suffix = match engine {
                    PluginEngine::Py => "py",
                    PluginEngine::Js => "js",
                };
                anyhow::ensure!(
                    path.extension().and_then(|s| s.to_str()) == Some(suffix),
                    "implementation suffix does not match engine"
                );
                class
            };
            anyhow::ensure!(
                !class.is_empty()
                    && (class.as_bytes()[0].is_ascii_alphabetic() || class.starts_with('_'))
                    && class
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                "implementation must name an exported class"
            );
        }
        for (i, left) in self.mounts.iter().enumerate() {
            for right in &self.mounts[i + 1..] {
                if matches!(left, PluginMount::Plan { .. } | PluginMount::Runtime { .. })
                    && left.point() == right.point()
                    && left.location() == right.location()
                {
                    anyhow::bail!("duplicate {} ID in plugin", left.point());
                }
            }
        }
        Ok(self)
    }
}

pub fn validate_definition_id(id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !id.is_empty() && id.trim() == id && !id.chars().any(char::is_control),
        "invalid definition ID"
    );
    Ok(())
}

pub fn parse_task_types(names: &[String]) -> anyhow::Result<Vec<crate::TaskType>> {
    anyhow::ensure!(!names.is_empty(), "Runtime task_types must not be empty");
    let mut types = Vec::with_capacity(names.len());
    for name in names {
        let ty = crate::TaskType::from_name(name)?;
        anyhow::ensure!(!types.contains(&ty), "duplicate Runtime TaskType: {name}");
        types.push(ty);
    }
    Ok(types)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> serde_json::Value {
        serde_json::json!({"plugin_version":"1.2.3", "description":"Example",
            "mounts":[{"point":"SingleAgentHook","implementation":"Hook"}]})
    }

    #[test]
    fn defaults_and_strict_mount_fields() {
        let declaration: PluginDeclaration = serde_json::from_value(config()).unwrap();
        let declaration = declaration
            .normalize("example", Some(PluginEngine::Py))
            .unwrap();
        assert_eq!(declaration.registration_mode, RegistrationMode::Direct);
        assert_eq!(declaration.fae_plugin_api_version, API_VERSION);
        let mut invalid = config();
        invalid["mounts"][0]["channel"] = "wrong".into();
        assert!(serde_json::from_value::<PluginDeclaration>(invalid).is_err());
        let mut model = config();
        model["fae_plugin_api_version"] = NAME_ROUTING_API_VERSION.into();
        model["mounts"][0]["point"] = "Models".into();
        assert!(serde_json::from_value::<PluginDeclaration>(model.clone()).is_err());
        model["mounts"][0]["name"] = r"vendor/model\.v2".into();
        let declaration = serde_json::from_value::<PluginDeclaration>(model.clone())
            .unwrap()
            .normalize("example", Some(PluginEngine::Py))
            .unwrap();
        assert_eq!(declaration.mounts[0].location(), Some(r"vendor/model\.v2"));
        assert!(
            serde_json::to_value(&declaration).unwrap()["mounts"][0]
                .get("model")
                .is_none()
        );
        model["mounts"][0]["model"] = "legacy-model".into();
        assert!(serde_json::from_value::<PluginDeclaration>(model).is_err());
    }

    #[test]
    fn name_routing_validates_patterns_in_rust() {
        for (point, field) in [
            ("Tools", "name"),
            ("Models", "name"),
            ("SingleAgentHook", "agent_id"),
        ] {
            for pattern in ["", "  ", "[", "a)|(?:b", r"(?=unsupported)", r"(a)\1"] {
                let raw = serde_json::json!({"plugin_version":"1.0.0","description":"Example",
                    "fae_plugin_api_version":NAME_ROUTING_API_VERSION,
                    "mounts":[{"point":point,"implementation":"Hook",(field):pattern}]});
                let error = serde_json::from_value::<PluginDeclaration>(raw)
                    .unwrap()
                    .normalize("example", Some(PluginEngine::Py))
                    .unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains(&format!("plugin example: {point}.{field}")),
                    "{error:#}"
                );
            }
        }
    }

    #[test]
    fn declared_id_must_match_loading_id() {
        let mut raw = config();
        raw["id"] = "example".into();
        let declaration: PluginDeclaration = serde_json::from_value(raw).unwrap();
        assert!(
            declaration
                .clone()
                .normalize("example", Some(PluginEngine::Py))
                .is_ok()
        );
        assert!(
            declaration
                .normalize("other", Some(PluginEngine::Py))
                .is_err()
        );
    }

    #[test]
    fn rejects_invalid_entries_and_versions() {
        for (field, value) in [
            ("plugin_version", "bad"),
            ("fae_plugin_api_version", "0.1.0"),
            ("description", ""),
        ] {
            let mut invalid = config();
            invalid[field] = value.into();
            let declaration: PluginDeclaration = serde_json::from_value(invalid).unwrap();
            assert!(
                declaration
                    .normalize("example", Some(PluginEngine::Py))
                    .is_err()
            );
        }
        let mut invalid = config();
        invalid["engine"] = "py".into();
        invalid["mounts"][0]["implementation"] = "../outside.py:Hook".into();
        let declaration: PluginDeclaration = serde_json::from_value(invalid).unwrap();
        assert!(declaration.normalize("example", None).is_err());
        assert!(validate_id("../example").is_err());
    }
}
