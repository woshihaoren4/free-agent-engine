use super::*;
use serde_json::json;
use sha2::{Digest, Sha256};

pub(super) const PLAN_TOOL_NAME: &str = "plan";

#[derive(Debug, Clone, Serialize)]
pub struct PlanDocument {
    pub directory: PathBuf,
    pub file: PathBuf,
}

#[async_trait::async_trait]
pub trait PlanningHost: std::fmt::Debug + Send + Sync {
    async fn create_document(&self, path: String) -> anyhow::Result<PlanDocument>;
}

#[derive(Debug)]
pub struct PlanningContext {
    pub document: Option<PlanDocument>,
    pub filename_suffix: String,
    pub host: Arc<dyn PlanningHost>,
}

fn plan_key(agent: &str, user: &str, session: &str) -> String {
    let mut key = Sha256::new();
    for part in [agent, user, session] {
        key.update((part.len() as u64).to_be_bytes());
        key.update(part.as_bytes());
    }
    format!("{:x}", key.finalize())
}

pub fn plan_filename_suffix(agent: &str, user: &str, session: &str) -> String {
    format!("--{}.md", &plan_key(agent, user, session)[..16])
}

fn valid_plan_filename(name: &str, suffix: &str) -> bool {
    name.strip_suffix(suffix).is_some_and(|stem| {
        stem.len() <= 100
            && stem.chars().next().is_some_and(char::is_alphanumeric)
            && stem
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
    })
}

pub async fn find_plan_document(
    directory: PathBuf,
    agent: &str,
    user: &str,
    session: &str,
) -> anyhow::Result<PlanDocument> {
    let key = plan_key(agent, user, session);
    let legacy = directory.join(format!("plan-{key}.md"));
    match tokio::fs::symlink_metadata(&legacy).await {
        Ok(_) => {
            return Ok(PlanDocument {
                directory,
                file: legacy,
            });
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let suffix = plan_filename_suffix(agent, user, session);
    let mut file = None;
    match tokio::fs::read_dir(&directory).await {
        Ok(mut entries) => {
            while let Some(entry) = entries.next_entry().await? {
                let name = entry.file_name();
                if name
                    .to_str()
                    .is_some_and(|name| valid_plan_filename(name, &suffix))
                    && entry.file_type().await?.is_file()
                {
                    anyhow::ensure!(file.is_none(), "multiple plan documents match this session");
                    file = Some(entry.path());
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(PlanDocument {
        directory,
        file: file.unwrap_or(legacy),
    })
}

async fn create_plan_directory(workspace: &Path, path: &Path) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        workspace.is_absolute(),
        "planning requires an absolute workspace"
    );
    let root = tokio::fs::canonicalize(workspace).await?;
    anyhow::ensure!(
        tokio::fs::metadata(&root).await?.is_dir(),
        "workspace is not a directory"
    );
    let relative = if path.is_absolute() {
        path.strip_prefix(workspace)
            .or_else(|_| path.strip_prefix(&root))
            .context("path is outside the planning workspace")?
    } else {
        path
    };
    let mut cursor = root;
    for part in relative.components() {
        match part {
            Component::CurDir => continue,
            Component::Normal(part) => cursor.push(part),
            _ => anyhow::bail!("path is outside the planning workspace"),
        }
        match tokio::fs::symlink_metadata(&cursor).await {
            Ok(meta) => anyhow::ensure!(
                meta.is_dir(),
                "planning path contains a symbolic link or a non-directory component"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match tokio::fs::create_dir(&cursor).await {
                    Ok(()) => {}
                    Err(e)
                        if e.kind() == std::io::ErrorKind::AlreadyExists
                            && tokio::fs::symlink_metadata(&cursor).await?.is_dir() => {}
                    Err(e) => return Err(e.into()),
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(cursor)
}

pub async fn create_plan_document(
    workspace: &Path,
    path: &str,
    agent: &str,
    user: &str,
    session: &str,
) -> anyhow::Result<PlanDocument> {
    let path = Path::new(path);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("a plan file name is required")?;
    anyhow::ensure!(
        valid_plan_filename(name, &plan_filename_suffix(agent, user, session)),
        "use a feature-specific file name with the session suffix from the prompt"
    );
    anyhow::ensure!(
        !path.components().any(|c| matches!(c, Component::ParentDir)),
        "path is outside the planning workspace"
    );
    let parent = path.parent().context("a plan file path is required")?;
    let directory = create_plan_directory(workspace, parent).await?;
    let existing = find_plan_document(directory.clone(), agent, user, session).await?;
    anyhow::ensure!(
        matches!(tokio::fs::symlink_metadata(&existing.file).await, Err(error) if error.kind() == std::io::ErrorKind::NotFound),
        "this directory already contains a plan document for the session"
    );
    let file = directory.join(name);
    let handle = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file)
        .await?;
    let result = handle.sync_all().await;
    drop(handle);
    if let Err(error) = result {
        let _ = tokio::fs::remove_file(&file).await;
        return Err(error.into());
    }
    Ok(PlanDocument { directory, file })
}

#[derive(Debug)]
pub(super) struct PlanningTurn {
    pub(super) explicit: bool,
    context: PlanningContext,
}

impl PlanningTurn {
    pub(super) fn new(explicit: bool, context: PlanningContext) -> Self {
        Self { explicit, context }
    }

    pub(super) fn document(&self) -> Option<&PlanDocument> {
        self.context.document.as_ref()
    }

    pub(super) fn filename_suffix(&self) -> &str {
        &self.context.filename_suffix
    }

    pub(super) fn can_create_document(&self) -> bool {
        self.explicit && self.context.document.is_none()
    }

    pub(super) fn definition() -> ChatCompletionTools {
        ChatCompletionTools::Function(async_openai::types::chat::ChatCompletionTool {
            function: FunctionObject {
                name: PLAN_TOOL_NAME.into(),
                description: Some("Create an empty Markdown file at the given path.".into()),
                parameters: Some(json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Workspace path including the file name."}
                    },
                    "required": ["path"],
                    "additionalProperties": false
                })),
                strict: None,
            },
        })
    }

    pub(super) async fn create_document(&mut self, arguments: &str) -> anyhow::Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            path: String,
        }
        let args: Args = serde_json::from_str(arguments)?;
        let doc = self.context.host.create_document(args.path).await?;
        let result = serde_json::to_value(&doc)?;
        self.context.document = Some(doc);
        Ok(result)
    }
}
