#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Agent,
    Workflow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RunState {
    Idle,
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MessageKind {
    User,
    Assistant,
    Reasoning,
    ToolCall,
    Tool,
    Workflow,
    Notice,
    System,
    Help,
    LogOutput,
    LogError,
    Error,
}
impl MessageKind {
    pub(super) fn is_tool(self) -> bool {
        matches!(self, Self::ToolCall | Self::Tool)
    }

    pub(super) fn folds_by_default(self) -> bool {
        !matches!(
            self,
            Self::User | Self::Assistant | Self::Help | Self::Error
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ContentVisibility {
    Hidden,
    Preview,
    Expanded,
}

#[derive(Debug)]
pub(super) struct Message {
    pub(super) kind: MessageKind,
    pub(super) title: String,
    pub(super) content: String,
    pub(super) stream_id: Option<String>,
    pub(super) visibility: ContentVisibility,
    pub(super) render_markdown: bool,
    pub(super) entry: Option<usize>,
    pub(super) sub_agent: Option<usize>,
    pub(super) steer: bool,
}
#[derive(Debug)]
pub(super) struct BufferedMessage {
    pub(super) kind: MessageKind,
    pub(super) title: String,
    pub(super) content: String,
}
impl Message {
    pub(super) fn new(
        kind: MessageKind,
        title: impl Into<String>,
        content: impl Into<String>,
        stream_id: Option<String>,
    ) -> Self {
        let content = content.into();
        let visibility = if !kind.folds_by_default() || content.is_empty() {
            ContentVisibility::Expanded
        } else if kind == MessageKind::ToolCall {
            ContentVisibility::Preview
        } else {
            ContentVisibility::Hidden
        };
        Self {
            kind,
            title: title.into(),
            visibility,
            content,
            stream_id,
            render_markdown: false,
            entry: None,
            sub_agent: None,
            steer: false,
        }
    }
    pub(super) fn is_collapsible(&self) -> bool {
        self.kind.folds_by_default() && !self.content.is_empty()
    }
    pub(super) fn shows_content(&self) -> bool {
        !self.is_collapsible() || self.visibility != ContentVisibility::Hidden
    }
    pub(super) fn toggle_content(&mut self) {
        if self.is_collapsible() {
            self.visibility = match self.visibility {
                ContentVisibility::Expanded => ContentVisibility::Hidden,
                ContentVisibility::Hidden | ContentVisibility::Preview => {
                    ContentVisibility::Expanded
                }
            };
        }
    }
}
