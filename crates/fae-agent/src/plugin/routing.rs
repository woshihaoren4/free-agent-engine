use std::{collections::HashSet, sync::Arc};

use anyhow::Context;
use regex::Regex;

use super::manager::PluginNode;
use super::{NAME_ROUTING_API_VERSION, PluginDeclaration, PluginMount, RegistrationMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Point {
    SingleAgent,
    Tools,
    Models,
}

impl Point {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::SingleAgent => "SingleAgentHook",
            Self::Tools => "Tools",
            Self::Models => "Models",
        }
    }
}

#[derive(Debug)]
pub(super) enum Matcher {
    All,
    Exact(String),
    Pattern(Regex),
}

impl Matcher {
    pub(super) fn compile(
        id: &str,
        declaration: &PluginDeclaration,
        mount: &PluginMount,
    ) -> anyhow::Result<Option<(Point, Self)>> {
        let (point, field, pattern) = match mount {
            PluginMount::SingleAgentHook { agent_id, .. } => {
                (Point::SingleAgent, "agent_id", agent_id.as_deref())
            }
            PluginMount::Tools { name, .. } => (Point::Tools, "name", Some(name.as_str())),
            PluginMount::Models { name, .. } => (Point::Models, "name", Some(name.as_str())),
            _ => return Ok(None),
        };
        let matcher = if let Some(pattern) = pattern {
            let label = format!("plugin {id}: {}.{field}", point.as_str());
            anyhow::ensure!(!pattern.trim().is_empty(), "{label} must not be empty");
            if declaration.fae_plugin_api_version == NAME_ROUTING_API_VERSION {
                let invalid = || format!("{label} has invalid regex {pattern:?}");
                // Validate separately so unmatched parentheses cannot escape the group.
                Regex::new(pattern).with_context(invalid)?;
                let anchored = Regex::new(&format!(r"\A(?:{pattern})\z"))
                    // In extended mode a trailing comment consumes the wrapper up to a newline.
                    .or_else(|_| Regex::new(&format!("\\A(?:{pattern}\n)\\z")))
                    .with_context(invalid)?;
                Self::Pattern(anchored)
            } else {
                Self::Exact(pattern.into())
            }
        } else {
            Self::All
        };
        Ok(Some((point, matcher)))
    }

    fn matches(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Exact(value) => value == name,
            Self::Pattern(regex) => regex.is_match(name),
        }
    }
}

#[derive(Debug)]
struct Member {
    point: Point,
    matcher: Matcher,
    key: String,
    plugin_id: String,
    implementation: String,
}

#[derive(Debug)]
pub(super) struct NodeRoutes {
    node: Arc<PluginNode>,
    members: Vec<Member>,
}

#[derive(Debug)]
pub(super) struct Selection {
    pub node: Arc<PluginNode>,
    pub members: Vec<String>,
}

impl NodeRoutes {
    pub(super) fn compile(node: Arc<PluginNode>) -> anyhow::Result<Self> {
        let mut members = Vec::new();
        for record in &node.members {
            for (index, mount) in record.declaration.mounts.iter().enumerate() {
                if let Some((point, matcher)) =
                    Matcher::compile(&record.id, &record.declaration, mount)?
                {
                    members.push(Member {
                        point,
                        matcher,
                        key: format!("{}:{index}", record.id),
                        plugin_id: record.id.clone(),
                        implementation: mount.implementation().into(),
                    });
                }
            }
        }
        Ok(Self { node, members })
    }

    pub(super) fn select(&self, point: Point, name: &str) -> Option<Selection> {
        let mut seen = HashSet::new();
        let members: Vec<_> = self
            .members
            .iter()
            .filter(|m| m.point == point && m.matcher.matches(name))
            .filter(|m| {
                point != Point::SingleAgent || seen.insert((&m.plugin_id, &m.implementation))
            })
            .map(|m| m.key.clone())
            .collect();
        (!members.is_empty()).then(|| Selection {
            node: self.node.clone(),
            members,
        })
    }
}

pub(super) fn unique(
    mut selected: Vec<Selection>,
    point: Point,
    name: &str,
) -> anyhow::Result<Option<Selection>> {
    if selected.len() > 1
        || selected.first().is_some_and(|entry| {
            entry.members.len() > 1
                && entry.node.members[0].declaration.registration_mode == RegistrationMode::Direct
        })
    {
        let hits = selected
            .iter()
            .flat_map(|entry| entry.members.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(", ");
        let code = if point == Point::Models {
            "plugin_model_conflict"
        } else {
            "plugin_mount_conflict"
        };
        anyhow::bail!("{code}: {} {name}: {hits}", point.as_str());
    }
    Ok(selected.pop())
}
