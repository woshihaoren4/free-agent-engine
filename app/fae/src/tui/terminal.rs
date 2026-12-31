use std::{
    collections::HashMap,
    fs::File,
    io::{self, IsTerminal, Write},
    ops::Range,
    path::{Path, PathBuf},
    time::Duration,
};

#[cfg(unix)]
use std::os::fd::AsFd;
#[cfg(windows)]
use std::os::windows::io::AsHandle;

use crossterm::{
    cursor::SetCursorStyle,
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event as TerminalEvent, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
        KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode, size,
        supports_keyboard_enhancement,
    },
};
use fae_agent::protocol::ExecutionMetrics;
use fae_agent::{ExecutionId, SessionEventData, SessionOutput};
use ratatui::{
    Frame, Terminal, TerminalOptions, Viewport,
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap},
};
use serde_json::Value;
use tokio_stream::StreamExt;
use tui_markdown::{AlertKind, Options as MarkdownOptions, StyleSheet, from_str_with_options};
use unicode_width::UnicodeWidthStr;

use super::file_browser::FileBrowser;
use super::input::{Composer, ComposerLayout, parse_steer};
use super::log_capture::{CapturedLog, LogCapture, LogKind};
#[cfg(test)]
use super::log_capture::{LogStream, captured_log_kind, strip_ansi};
use super::render::{message_heading, plain_transcript};
use super::state::{BufferedMessage, ContentVisibility, Message, MessageKind, Mode, RunState};
use super::tool_display::{Call, Status, ToolDisplay, stop_model_output, tool_events};

const SPINNER: &[&str] = &["-", "\\", "|", "/"];
const OUTPUT_STATUS: &str = "Outputting...";
const OUTPUT_ANIMATION_STEPS: usize = OUTPUT_STATUS.len() + 3;
const NOTICE_HEADING: (Color, Modifier) = (Color::Blue, Modifier::BOLD);
const PAGE_SCROLL_LINES: u16 = 8;
const MOUSE_SCROLL_LINES: u16 = 3;
const TOOL_PREVIEW_ROWS: u16 = 3;
const LOG_PREVIEW_CHARS: usize = 250;
const ADD_IMAGE_LABEL: &str = " + Add image";
const IMAGES_LABEL: &str = "  Images: ";
const REMOVE_IMAGE_LABEL: &str = " [x]";

fn open_terminal_output() -> io::Result<File> {
    #[cfg(unix)]
    {
        return io::stdout().as_fd().try_clone_to_owned().map(File::from);
    }
    #[cfg(windows)]
    {
        return io::stdout()
            .as_handle()
            .try_clone_to_owned()
            .map(File::from);
    }
}

#[derive(Debug)]
pub enum PromptAction {
    Submit { text: String, images: Vec<String> },
    Exit,
}

#[derive(Debug, PartialEq, Eq)]
enum RunningAction {
    None,
    Exit,
    Stop,
    Steer(String),
    SessionQuery(String),
    InvalidSteer,
}

pub enum UiAction {
    Stop,
    Steer(String),
    SessionQuery(String),
    Exit,
}

fn parse_running_command(input: &str) -> RunningAction {
    if input.trim() == "/stop" {
        RunningAction::Stop
    } else if crate::session_command::parse(input).is_some() {
        RunningAction::SessionQuery(input.into())
    } else {
        parse_steer(input)
            .map(ToOwned::to_owned)
            .map_or(RunningAction::InvalidSteer, RunningAction::Steer)
    }
}

pub struct TerminalUi {
    terminal: Terminal<CrosstermBackend<File>>,
    events: EventStream,
    log_capture: LogCapture,
    alternate_screen: bool,
    keyboard_enhancement: bool,
    copy_mode: bool,
    color: bool,
    mode: Mode,
    agent_name: String,
    user_id: Option<String>,
    model: String,
    subject: String,
    turn_metrics: Option<ExecutionMetrics>,
    cwd: String,
    messages: Vec<Message>,
    child_streams: HashMap<String, Vec<BufferedMessage>>,
    output_receipts: std::collections::HashSet<String>,
    invocation_agents: HashMap<(fae_agent::ExecutionId, fae_agent::InvocationId), String>,
    tools: ToolDisplay,
    composer: Composer,
    attachments: Vec<String>,
    file_browser: Option<FileBrowser>,
    input_history: HashMap<String, Vec<String>>,
    history_index: Option<usize>,
    history_draft: String,
    scroll_from_bottom: u16,
    transcript_anchor: Option<TranscriptAnchor>,
    state: RunState,
    spinner: usize,
}

impl TerminalUi {
    pub fn new(
        mode: Mode,
        agent_name: impl Into<String>,
        user_id: Option<String>,
        model: impl Into<String>,
        subject: impl Into<String>,
        color: bool,
        no_alt_screen: bool,
    ) -> anyhow::Result<Self> {
        let mut terminal_output = open_terminal_output()?;
        anyhow::ensure!(
            io::stdin().is_terminal() && terminal_output.is_terminal(),
            "interactive mode requires a terminal"
        );
        enable_raw_mode()?;
        let alternate_screen = !no_alt_screen;
        let keyboard_enhancement = supports_keyboard_enhancement().unwrap_or(false);
        let terminal = (|| -> anyhow::Result<_> {
            if keyboard_enhancement {
                execute!(
                    terminal_output,
                    PushKeyboardEnhancementFlags(
                        KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    )
                )?;
            }
            execute!(
                terminal_output,
                EnableBracketedPaste,
                EnableMouseCapture,
                SetCursorStyle::BlinkingBar
            )?;
            if alternate_screen {
                execute!(terminal_output, EnterAlternateScreen)?;
            }

            let backend = CrosstermBackend::new(terminal_output);
            let mut terminal = if alternate_screen {
                Terminal::new(backend)?
            } else {
                let (_, height) = size()?;
                Terminal::with_options(
                    backend,
                    TerminalOptions {
                        viewport: Viewport::Inline(height.saturating_sub(1)),
                    },
                )?
            };
            terminal.clear()?;
            Ok(terminal)
        })();
        let mut terminal = match terminal {
            Ok(terminal) => terminal,
            Err(error) => {
                let _ = disable_raw_mode();
                if let Ok(mut terminal_output) = open_terminal_output() {
                    let _ = execute!(
                        terminal_output,
                        DisableMouseCapture,
                        DisableBracketedPaste,
                        SetCursorStyle::DefaultUserShape
                    );
                    if keyboard_enhancement {
                        let _ = execute!(terminal_output, PopKeyboardEnhancementFlags);
                    }
                    if alternate_screen {
                        let _ = execute!(terminal_output, LeaveAlternateScreen);
                    }
                }
                return Err(error);
            }
        };
        let log_capture = match LogCapture::new() {
            Ok(capture) => capture,
            Err(error) => {
                let _ = terminal.show_cursor();
                let _ = execute!(
                    terminal.backend_mut(),
                    DisableMouseCapture,
                    DisableBracketedPaste,
                    SetCursorStyle::DefaultUserShape
                );
                if keyboard_enhancement {
                    let _ = execute!(terminal.backend_mut(), PopKeyboardEnhancementFlags);
                }
                if alternate_screen {
                    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
                }
                let _ = disable_raw_mode();
                return Err(error.into());
            }
        };

        Ok(Self {
            terminal,
            events: EventStream::new(),
            log_capture,
            alternate_screen,
            keyboard_enhancement,
            copy_mode: false,
            color,
            mode,
            agent_name: agent_name.into(),
            user_id,
            model: model.into(),
            subject: subject.into(),
            turn_metrics: None,
            cwd: display_cwd(),
            messages: Vec::new(),
            child_streams: HashMap::new(),
            output_receipts: std::collections::HashSet::new(),
            invocation_agents: HashMap::new(),
            tools: ToolDisplay::default(),
            composer: Composer::default(),
            attachments: Vec::new(),
            file_browser: None,
            input_history: HashMap::new(),
            history_index: None,
            history_draft: String::new(),
            scroll_from_bottom: 0,
            transcript_anchor: None,
            state: RunState::Idle,
            spinner: 0,
        })
    }

    pub fn push_user(&mut self, execution: &ExecutionId, content: impl Into<String>) {
        self.push_agent_input(execution, user_title(&self.agent_name), content, false);
    }

    pub(crate) fn has_execution_input(&self, execution: &ExecutionId) -> bool {
        self.tools.has_user(execution)
    }

    pub(crate) fn prepend_history(
        &mut self,
        messages: Vec<fae_agent::SessionMessage>,
        reveal: bool,
    ) {
        let restored = messages.into_iter().filter_map(|message| {
            use fae_agent::SessionMessageRole::*;
            let mut content = message.content;
            match message.role {
                User => {
                    if let Some(images) = message.images.filter(|images| !images.is_empty()) {
                        if !content.is_empty() {
                            content.push('\n');
                        }
                        content.push_str(&format!("[Images: {}]", images.len()));
                    }
                    Some(Message::new(
                        MessageKind::User,
                        user_title(&self.agent_name),
                        content,
                        None,
                    ))
                }
                Assistant => {
                    let mut restored = Message::new(
                        MessageKind::Assistant,
                        agent_title(&self.agent_name, "Assistant"),
                        content,
                        None,
                    );
                    restored.render_markdown = true;
                    Some(restored)
                }
                Summary | SubAgent => None,
            }
        });
        self.messages.splice(..0, restored);
        if reveal {
            let ([_, area, ..], _) = frame_areas(
                self.terminal.get_frame().area(),
                &self.composer,
                self.turn_metrics.as_ref(),
            );
            let layout = self.transcript_layout(transcript_inner(area));
            self.scroll_from_bottom = layout.scroll_limit();
            self.transcript_anchor = None;
        }
    }

    pub fn push_steer(&mut self, execution: &ExecutionId, content: impl Into<String>) {
        self.push_agent_input(execution, self.title("Steer"), content, true);
    }

    fn push_agent_input(
        &mut self,
        execution: &ExecutionId,
        title: String,
        content: impl Into<String>,
        steer: bool,
    ) {
        stop_model_output(&mut self.messages);
        let entry = self.messages.len();
        let mut message = Message::new(MessageKind::User, title, content, None);
        message.entry = Some(entry);
        message.steer = steer;
        self.messages.push(message);
        self.tools.user(execution, entry);
        self.scroll_from_bottom = 0;
        self.transcript_anchor = None;
    }

    pub fn push_system(&mut self, content: impl Into<String>) {
        self.push_message(MessageKind::System, content);
    }

    pub(crate) fn push_query_result(&mut self, content: &str) {
        let mut message = self.transcript_message(MessageKind::System, content);
        message.visibility = ContentVisibility::Expanded;
        self.messages.push(message);
        self.scroll_from_bottom = 0;
    }

    pub(crate) fn push_help(&mut self, content: impl Into<String>) {
        self.push_message(MessageKind::Help, content);
    }

    pub fn push_notice(&mut self, content: impl Into<String>) {
        self.push_message(MessageKind::Notice, content);
    }

    pub fn push_error(&mut self, error: impl Into<String>) {
        self.finish_stream();
        let error = error.into();
        if self
            .messages
            .last()
            .is_some_and(|message| message.kind == MessageKind::Error && message.content == error)
        {
            return;
        }
        self.messages
            .push(Message::new(MessageKind::Error, "ERROR", error, None));
        self.state = RunState::Failed;
        self.scroll_from_bottom = 0;
    }

    fn push_message(&mut self, kind: MessageKind, content: impl Into<String>) {
        self.finish_stream();
        let content = content.into();
        self.messages.push(self.transcript_message(kind, &content));
        self.scroll_from_bottom = 0;
    }

    fn transcript_message(&self, kind: MessageKind, content: &str) -> Message {
        let (title, details) = content.split_once('\n').unwrap_or((content, ""));
        Message::new(kind, self.title(title), details, None)
    }

    pub fn clear_transcript(&mut self) {
        self.messages.clear();
        self.child_streams.clear();
        self.tools = ToolDisplay::default();
        self.invocation_agents.clear();
        self.output_receipts.clear();
        self.scroll_from_bottom = 0;
        self.transcript_anchor = None;
    }

    pub fn clear_session_display(&mut self) {
        self.clear_transcript();
        self.turn_metrics = None;
        self.input_history.remove(&self.subject);
        self.history_index = None;
        self.history_draft.clear();
    }

    pub fn set_subject(&mut self, subject: impl Into<String>) {
        self.subject = subject.into();
        self.turn_metrics = None;
        self.history_index = None;
        self.history_draft.clear();
    }

    pub(crate) fn set_turn_metrics(&mut self, session: &str, metrics: ExecutionMetrics) {
        if self.mode == Mode::Agent && self.subject == session {
            self.turn_metrics = Some(metrics);
        }
    }

    pub(crate) fn refresh(&mut self) -> anyhow::Result<()> {
        self.draw()
    }

    pub fn set_execution_model(&mut self, model: &fae_agent::ModelRef) {
        // Agent mode keeps the configured model, including during sub-agent calls.
        if self.mode == Mode::Workflow && !model.model.trim().is_empty() {
            self.model.clone_from(&model.model);
        }
    }

    pub fn finish_execution(&mut self) {
        finalize_execution_messages(&mut self.messages);
        self.tools.finish();
        self.invocation_agents.clear();
        self.state = RunState::Completed;
    }

    pub(crate) fn recover_agent_result(&mut self, execution: &ExecutionId, content: String) {
        if content.is_empty() {
            return;
        }
        let title = agent_title(&self.agent_name, "Assistant");
        if let Some(entry) = self.tools.last_answer(execution)
            && let Some(message) = self.messages.iter_mut().rev().find(|message| {
                message.entry == Some(entry)
                    && message.title == title
                    && (content == message.content
                        || (!self.tools.lists.contains_key(&entry)
                            && content.starts_with(&message.content)))
            })
        {
            message.content = content;
            message.render_markdown = true;
            message.stream_id = None;
        } else {
            let entry = self.messages.len();
            let mut message = Message::new(MessageKind::Assistant, title, content, None);
            message.entry = Some(entry);
            message.render_markdown = true;
            self.messages.push(message);
            self.tools.attach_pending(execution, Some(entry));
        }
        self.scroll_from_bottom = 0;
    }

    pub fn apply_invocation_changed(&mut self, changed: &fae_agent::protocol::InvocationChanged) {
        if self.mode == Mode::Agent {
            self.tools.invocation(
                &mut self.messages,
                &changed.execution_id,
                &changed.invocation,
            );
        }
        if let Some(model) = &changed.invocation.model {
            self.set_execution_model(model);
        }
        if let Some(name) = changed
            .invocation
            .agent_id
            .as_ref()
            .or(changed.invocation.workflow_id.as_ref())
            .filter(|name| !name.trim().is_empty())
        {
            self.invocation_agents.insert(
                (
                    changed.execution_id.clone(),
                    changed.invocation.invocation_id.clone(),
                ),
                name.clone(),
            );
        }
    }

    pub fn workflow_result(&mut self, output: &Value) {
        self.finish_stream();
        self.messages.push(Message::new(
            MessageKind::Workflow,
            self.title("Workflow result"),
            pretty_value(output),
            None,
        ));
        self.state = RunState::Completed;
        self.scroll_from_bottom = 0;
    }

    pub async fn wait_for_close(&mut self) -> anyhow::Result<()> {
        loop {
            self.draw()?;
            let Some(event) = self.events.next().await else {
                return Ok(());
            };
            match event? {
                TerminalEvent::Key(key) if key.kind == KeyEventKind::Press => {
                    if self.handle_copy_mode_key(key)? {
                        continue;
                    }
                    match (key.code, key.modifiers) {
                        (KeyCode::Enter | KeyCode::Esc, _)
                        | (KeyCode::Char('c' | 'd'), KeyModifiers::CONTROL) => return Ok(()),
                        (KeyCode::PageUp, _) => self.scroll_up(PAGE_SCROLL_LINES),
                        (KeyCode::PageDown, _) => self.scroll_down(PAGE_SCROLL_LINES),
                        _ => {}
                    }
                }
                TerminalEvent::Mouse(mouse) if !self.copy_mode => self.handle_mouse(mouse),
                TerminalEvent::Resize(_, _) => {}
                _ => {}
            }
        }
    }

    pub async fn prompt(&mut self) -> anyhow::Result<PromptAction> {
        self.state = RunState::Idle;
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        loop {
            self.draw()?;
            tokio::select! {
                event = self.events.next() => {
                    let Some(event) = event else {
                        return Ok(PromptAction::Exit);
                    };
                    match event? {
                        TerminalEvent::Key(key) if key.kind == KeyEventKind::Press => {
                            if self.file_browser.is_some() {
                                self.handle_file_browser_key(key);
                                continue;
                            }
                            if self.handle_copy_mode_key(key)? {
                                continue;
                            }
                            if let Some(action) = self.handle_prompt_key(key) {
                                return Ok(action);
                            }
                        }
                        TerminalEvent::Paste(content)
                            if !self.copy_mode && self.file_browser.is_none() =>
                        {
                            self.composer.insert(&content);
                        }
                        TerminalEvent::Mouse(mouse) if !self.copy_mode => self.handle_mouse(mouse),
                        TerminalEvent::Resize(_, _) => {}
                        _ => {}
                    }
                }
                _ = tick.tick() => {}
            }
        }
    }

    pub async fn running_action(&mut self, can_steer: bool) -> anyhow::Result<UiAction> {
        self.state = RunState::Running;
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        loop {
            self.draw()?;
            tokio::select! {
                input = self.events.next() => {
                    let Some(input) = input else {
                        return Ok(UiAction::Exit);
                    };
                    match input? {
                        TerminalEvent::Key(key) if key.kind == KeyEventKind::Press => {
                            if self.handle_copy_mode_key(key)? {
                                continue;
                            }
                            match self.handle_running_key(key, can_steer) {
                                RunningAction::None => {}
                                RunningAction::Exit => return Ok(UiAction::Exit),
                                RunningAction::Stop => return Ok(UiAction::Stop),
                                RunningAction::Steer(content) => {
                                    return Ok(UiAction::Steer(content));
                                }
                                RunningAction::SessionQuery(text) => {
                                    return Ok(UiAction::SessionQuery(text));
                                }
                                RunningAction::InvalidSteer => {
                                    self.push_system(
                                        "Invalid running command\nUse `/steer <message>` or `/stop` while the agent is running.",
                                    );
                                }
                            }
                        }
                        TerminalEvent::Paste(content)
                            if !self.copy_mode =>
                        {
                            self.composer.insert(&content);
                        }
                        TerminalEvent::Mouse(mouse) if !self.copy_mode => {
                            self.handle_mouse(mouse);
                        }
                        TerminalEvent::Resize(_, _) => {}
                        _ => {}
                    }
                }
                _ = tick.tick() => {
                    self.spinner = (self.spinner + 1) % OUTPUT_ANIMATION_STEPS;
                }
            }
        }
    }

    pub fn apply_session_output(&mut self, event: SessionOutput) -> anyhow::Result<bool> {
        let terminal = event.is_terminal();
        let nested = event.parament_plan_id.is_some();
        let source = event.runtime_id.as_deref().unwrap_or_default();
        let agent_name = event
            .agent_name
            .as_deref()
            .unwrap_or(&self.agent_name)
            .to_string();
        let run_id = format!(
            "{}:{}:{}",
            event.node_id.as_deref().unwrap_or_default(),
            event.plan_id.as_deref().unwrap_or_default(),
            agent_name
        );
        let stream_id = format!("{run_id}:{source}");
        let title = |label: &str| agent_title(&agent_name, label);
        match event.event_data()? {
            SessionEventData::ModelReasoning { content } => {
                let title = title("Thinking");
                if nested {
                    self.buffer_child_stream(run_id, MessageKind::Reasoning, title, content);
                } else {
                    self.append_stream(MessageKind::Reasoning, &title, stream_id, content);
                }
            }
            SessionEventData::ModelOutput { content, .. } => {
                let title = title("Assistant");
                if nested {
                    self.buffer_child_stream(run_id, MessageKind::Assistant, title, content);
                } else {
                    self.append_stream(MessageKind::Assistant, &title, stream_id, content);
                }
            }
            data @ (SessionEventData::CompressionStarted { .. }
            | SessionEventData::CompressionCompleted { .. }) => {
                self.flush_child_streams(&run_id, None);
                self.finish_stream();
                self.messages.extend(compression_notice(&agent_name, data));
            }
            SessionEventData::ToolCall { arguments, .. } => {
                self.flush_child_streams(&run_id, None);
                self.finish_stream();
                self.messages.push(Message::new(
                    MessageKind::ToolCall,
                    title(&format!("Called {source}")),
                    pretty_json_text(&arguments),
                    None,
                ));
            }
            SessionEventData::ToolOutput {
                output, completed, ..
            } => {
                self.flush_child_streams(&run_id, None);
                self.finish_stream();
                self.messages.push(Message::new(
                    MessageKind::Tool,
                    title(&format!(
                        "{} {}",
                        if completed { "Completed" } else { "Running" },
                        source
                    )),
                    pretty_json_text(&output),
                    None,
                ));
            }
            SessionEventData::NodeCompleted { output, finished } => {
                self.flush_child_streams(&run_id, None);
                self.finish_stream();
                self.messages.push(Message::new(
                    MessageKind::Workflow,
                    title(
                        if finished {
                            "Workflow complete".to_string()
                        } else {
                            format!("Completed {}", event.node_id.as_deref().unwrap_or(source))
                        }
                        .as_str(),
                    ),
                    if output.is_null() {
                        String::new()
                    } else {
                        pretty_value(&output)
                    },
                    None,
                ));
            }
            SessionEventData::Failed { error } => {
                self.flush_child_streams(&run_id, None);
                self.push_error(error);
            }
            SessionEventData::Custom {
                event_type,
                content,
            } => {
                self.flush_child_streams(&run_id, None);
                self.finish_stream();
                self.messages.push(Message::new(
                    MessageKind::System,
                    title(&event_type),
                    compact_value(&content),
                    None,
                ));
            }
            SessionEventData::Completed { content } => {
                let assistant_title = title("Assistant");
                if nested {
                    self.flush_child_streams(&run_id, Some((assistant_title, content)));
                } else {
                    finalize_assistant_message(&mut self.messages, &assistant_title, content);
                }
            }
            SessionEventData::TurnStarted { .. }
            | SessionEventData::UserInput { .. }
            | SessionEventData::ModelResponseStarted { .. }
            | SessionEventData::ModelResponseEnded { .. } => {}
        }
        self.scroll_from_bottom = 0;
        Ok(terminal)
    }

    pub fn apply_output_delta(
        &mut self,
        delta: &fae_agent::protocol::OutputDelta,
    ) -> anyhow::Result<()> {
        let agent_name = self
            .invocation_agents
            .get(&(delta.execution_id.clone(), delta.invocation_id.clone()))
            .unwrap_or(&self.agent_name);
        if self.mode == Mode::Agent {
            use fae_agent::protocol::{ContentBlock, OutputSource};
            match &delta.source {
                OutputSource::Model => {
                    if let Some(reasoning) = delta.reasoning() {
                        self.tools.model(
                            &mut self.messages,
                            delta,
                            MessageKind::Reasoning,
                            "Thinking",
                            reasoning,
                        );
                    } else {
                        let title = agent_title(agent_name, "Assistant");
                        for block in &delta.content {
                            if let ContentBlock::Text { text } = block {
                                self.tools.model(
                                    &mut self.messages,
                                    delta,
                                    MessageKind::Assistant,
                                    &title,
                                    text,
                                );
                            }
                        }
                    }
                    return Ok(());
                }
                OutputSource::Tool { tool_name } => {
                    for event in tool_events(delta) {
                        let (event, task_id) = event?;
                        let call = self.tools.tool(delta, agent_name, &event);
                        if call.is_some() {
                            self.tools.stop_output_for_tool(&mut self.messages, delta);
                        }
                        if let Some(mut message) =
                            tool_transcript_message(agent_name, tool_name.as_deref(), event)
                        {
                            if let Some(call) = call {
                                message.entry =
                                    self.tools
                                        .delegation(&mut self.messages, delta, call, task_id);
                            }
                            self.messages.push(message);
                        }
                    }
                    return Ok(());
                }
                _ => {}
            }
        }
        apply_output_delta(
            &mut self.messages,
            &mut self.output_receipts,
            delta,
            agent_name,
        )?;
        self.scroll_from_bottom = 0;
        Ok(())
    }

    fn append_stream(
        &mut self,
        kind: MessageKind,
        title: &str,
        stream_id: String,
        content: String,
    ) {
        append_stream_message(&mut self.messages, kind, title, stream_id, content);
    }

    fn buffer_child_stream(
        &mut self,
        run_id: String,
        kind: MessageKind,
        title: String,
        content: String,
    ) {
        buffer_child_stream_message(&mut self.child_streams, run_id, kind, title, content);
    }

    fn flush_child_streams(&mut self, run_id: &str, completed_assistant: Option<(String, String)>) {
        flush_child_stream_messages(
            &mut self.child_streams,
            &mut self.messages,
            run_id,
            completed_assistant,
        );
    }

    fn finish_stream(&mut self) {
        for message in &mut self.messages {
            message.stream_id = None;
        }
    }

    fn title(&self, label: &str) -> String {
        agent_title(&self.agent_name, label)
    }

    fn handle_copy_mode_key(&mut self, key: KeyEvent) -> anyhow::Result<bool> {
        if self.copy_mode {
            if matches!(key.code, KeyCode::F(2) | KeyCode::Esc) {
                self.set_copy_mode(false)?;
            }
            return Ok(true);
        }
        if key.code == KeyCode::F(2) {
            self.set_copy_mode(true)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn set_copy_mode(&mut self, enabled: bool) -> anyhow::Result<()> {
        if self.copy_mode == enabled {
            return Ok(());
        }
        if enabled {
            self.copy_mode = true;
            self.draw_current()?;
            if let Err(error) = execute!(self.terminal.backend_mut(), DisableMouseCapture) {
                self.copy_mode = false;
                return Err(error.into());
            }
        } else {
            execute!(self.terminal.backend_mut(), EnableMouseCapture)?;
            self.copy_mode = false;
        }
        Ok(())
    }

    fn handle_prompt_key(&mut self, key: KeyEvent) -> Option<PromptAction> {
        match (key.code, key.modifiers) {
            (KeyCode::Char('c'), modifiers) if modifiers.contains(KeyModifiers::CONTROL) => {
                return Some(PromptAction::Exit);
            }
            (KeyCode::Char('d'), modifiers)
                if modifiers.contains(KeyModifiers::CONTROL) && self.composer.text.is_empty() =>
            {
                return Some(PromptAction::Exit);
            }
            (KeyCode::Char('o'), modifiers) if modifiers.contains(KeyModifiers::CONTROL) => {
                self.pick_files();
            }
            (KeyCode::Char('j'), modifiers) if modifiers.contains(KeyModifiers::CONTROL) => {
                self.composer.insert("\n");
            }
            (KeyCode::Enter, modifiers)
                if modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                self.composer.insert("\n");
            }
            (KeyCode::Enter, _) => {
                let text = self.composer.take().unwrap_or_default();
                if !text.is_empty() || !self.attachments.is_empty() {
                    if !text.is_empty() {
                        let history = self.input_history.entry(self.subject.clone()).or_default();
                        if history.last() != Some(&text) {
                            history.push(text.clone());
                        }
                    }
                    self.history_index = None;
                    self.history_draft.clear();
                    return Some(PromptAction::Submit {
                        text,
                        images: std::mem::take(&mut self.attachments),
                    });
                }
            }
            (KeyCode::Char(character), modifiers)
                if !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.composer.insert(&character.to_string());
            }
            (KeyCode::Backspace, _) => self.composer.backspace(),
            (KeyCode::Delete, _) => self.composer.delete(),
            (KeyCode::Left, _) => self.composer.move_left(),
            (KeyCode::Right, _) => self.composer.move_right(),
            (KeyCode::Home, _) => self.composer.move_home(),
            (KeyCode::End, _) => self.composer.move_end(),
            (KeyCode::Up, _) if !self.composer.text.contains('\n') => {
                self.navigate_history(true);
            }
            (KeyCode::Down, _) if !self.composer.text.contains('\n') => {
                self.navigate_history(false);
            }
            (KeyCode::PageUp, _) => self.scroll_up(PAGE_SCROLL_LINES),
            (KeyCode::PageDown, _) => self.scroll_down(PAGE_SCROLL_LINES),
            _ => {}
        }
        None
    }

    fn pick_files(&mut self) {
        #[cfg(not(target_os = "linux"))]
        {
            let Some(files) = rfd::FileDialog::new()
                .set_directory(&self.cwd)
                .add_filter("Images", &["png", "jpg", "jpeg", "gif", "webp"])
                .pick_files()
            else {
                return;
            };
            self.add_attachments(files);
        }

        #[cfg(target_os = "linux")]
        {
            self.file_browser = Some(FileBrowser::new(&self.cwd));
        }
    }

    fn add_attachments(&mut self, files: impl IntoIterator<Item = PathBuf>) {
        for file in files {
            let file = file.canonicalize().unwrap_or(file);
            if !file.is_file() {
                continue;
            }
            let file = file.display().to_string();
            if !self.attachments.contains(&file) {
                self.attachments.push(file);
            }
        }
    }

    fn handle_file_browser_key(&mut self, key: KeyEvent) {
        let mut attach = false;
        let mut close = false;
        let Some(browser) = self.file_browser.as_mut() else {
            return;
        };
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => close = true,
            (KeyCode::Up, _) => browser.move_cursor(-1),
            (KeyCode::Down, _) => browser.move_cursor(1),
            (KeyCode::PageUp, _) => browser.move_cursor(-(PAGE_SCROLL_LINES as isize)),
            (KeyCode::PageDown, _) => browser.move_cursor(PAGE_SCROLL_LINES as isize),
            (KeyCode::Home, _) => browser.move_to_start(),
            (KeyCode::End, _) => browser.move_to_end(),
            (KeyCode::Backspace | KeyCode::Left, _) => browser.go_to_parent(),
            (KeyCode::Enter, modifiers) if modifiers.contains(KeyModifiers::CONTROL) => {
                attach = browser.selected_count() > 0;
            }
            (KeyCode::Enter | KeyCode::Right, _) => browser.activate(),
            (KeyCode::Char(' '), _) => browser.toggle_selected(),
            (KeyCode::Char('a' | 'A'), modifiers)
                if !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                attach = browser.selected_count() > 0;
            }
            _ => {}
        }
        if close {
            self.file_browser = None;
        } else if attach {
            let files = self
                .file_browser
                .take()
                .map(|browser| browser.selected_paths())
                .unwrap_or_default();
            self.add_attachments(files);
        }
    }

    fn navigate_history(&mut self, older: bool) {
        let Some(history) = self
            .input_history
            .get(&self.subject)
            .filter(|items| !items.is_empty())
        else {
            return;
        };
        let next = if older {
            match self.history_index {
                Some(0) => 0,
                Some(index) => index - 1,
                None => {
                    self.history_draft = self.composer.text.clone();
                    history.len() - 1
                }
            }
        } else {
            match self.history_index {
                Some(index) if index + 1 < history.len() => index + 1,
                Some(_) => {
                    self.history_index = None;
                    self.composer.text = std::mem::take(&mut self.history_draft);
                    self.composer.cursor = self.composer.text.len();
                    self.composer.follow_cursor();
                    return;
                }
                None => return,
            }
        };
        self.history_index = Some(next);
        self.composer.text = history[next].clone();
        self.composer.cursor = self.composer.text.len();
        self.composer.follow_cursor();
    }

    fn handle_running_key(&mut self, key: KeyEvent, can_steer: bool) -> RunningAction {
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => RunningAction::Exit,
            (KeyCode::Char('c'), modifiers) if modifiers.contains(KeyModifiers::CONTROL) => {
                RunningAction::Exit
            }
            (KeyCode::PageUp, _) => {
                self.scroll_up(PAGE_SCROLL_LINES);
                RunningAction::None
            }
            (KeyCode::PageDown, _) => {
                self.scroll_down(PAGE_SCROLL_LINES);
                RunningAction::None
            }
            (KeyCode::Char('j'), modifiers) if modifiers.contains(KeyModifiers::CONTROL) => {
                self.composer.insert("\n");
                RunningAction::None
            }
            (KeyCode::Enter, modifiers)
                if modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                self.composer.insert("\n");
                RunningAction::None
            }
            (KeyCode::Enter, _) => self.composer.take().map_or(RunningAction::None, |input| {
                let action = parse_running_command(&input);
                if can_steer || action == RunningAction::Stop {
                    action
                } else {
                    RunningAction::None
                }
            }),
            (KeyCode::Char(character), modifiers)
                if !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.composer.insert(&character.to_string());
                RunningAction::None
            }
            (KeyCode::Backspace, _) => {
                self.composer.backspace();
                RunningAction::None
            }
            (KeyCode::Delete, _) => {
                self.composer.delete();
                RunningAction::None
            }
            (KeyCode::Left, _) => {
                self.composer.move_left();
                RunningAction::None
            }
            (KeyCode::Right, _) => {
                self.composer.move_right();
                RunningAction::None
            }
            (KeyCode::Home, _) => {
                self.composer.move_home();
                RunningAction::None
            }
            (KeyCode::End, _) => {
                self.composer.move_end();
                RunningAction::None
            }
            _ => RunningAction::None,
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) {
        if self.file_browser.is_some() {
            return;
        }
        let frame_area = self.terminal.get_frame().area();
        let ([_, _, _, composer_area, attachment_area, _], layout) =
            frame_areas(frame_area, &self.composer, self.turn_metrics.as_ref());
        let max_composer_scroll =
            layout.max_vertical_scroll(composer_area.height.saturating_sub(2));
        let composer_is_editable = matches!(self.state, RunState::Idle | RunState::Failed)
            || self.state == RunState::Running && self.mode == Mode::Agent;
        let over_scrollable_composer = composer_is_editable
            && max_composer_scroll > 0
            && mouse.row >= composer_area.y
            && mouse.row < composer_area.bottom();
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left)
                if matches!(self.state, RunState::Idle | RunState::Failed)
                    && self.mode == Mode::Agent
                    && mouse.row == attachment_area.y
                    && mouse.column >= attachment_area.x
                    && mouse.column < attachment_area.right() =>
            {
                let column = mouse.column.saturating_sub(attachment_area.x);
                if let Some(index) = attachment_remove_index(&self.attachments, column) {
                    self.attachments.remove(index);
                } else if column < ADD_IMAGE_LABEL.width() as u16 {
                    self.pick_files();
                }
            }
            MouseEventKind::ScrollUp if over_scrollable_composer => {
                self.composer
                    .scroll_up(MOUSE_SCROLL_LINES, max_composer_scroll);
            }
            MouseEventKind::ScrollDown if over_scrollable_composer => {
                self.composer.scroll_down(MOUSE_SCROLL_LINES);
            }
            MouseEventKind::ScrollUp => self.scroll_up(MOUSE_SCROLL_LINES),
            MouseEventKind::ScrollDown => self.scroll_down(MOUSE_SCROLL_LINES),
            MouseEventKind::Down(MouseButton::Left) => {
                self.toggle_message_at(mouse.column, mouse.row);
            }
            _ => {}
        }
    }

    fn toggle_message_at(&mut self, column: u16, row: u16) {
        let frame_area = self.terminal.get_frame().area();
        let ([_, transcript_area, ..], _) =
            frame_areas(frame_area, &self.composer, self.turn_metrics.as_ref());
        let area = transcript_inner(transcript_area);
        let position = Position::new(column, row);
        if self.mode == Mode::Agent {
            let mut scroll = self.scroll_from_bottom;
            if let Some(anchor) = self.transcript_anchor {
                scroll = self
                    .transcript_layout(area)
                    .anchored_scroll(anchor)
                    .unwrap_or(scroll);
            }
            if let Some(anchor) = toggle_agent_transcript(
                &mut self.messages,
                &mut self.tools,
                &self.agent_name,
                area,
                &mut scroll,
                position,
            ) {
                self.scroll_from_bottom = scroll;
                self.transcript_anchor = match anchor.target {
                    Disclosure::Call(index) if self.tools.calls[index].expanded => Some(anchor),
                    Disclosure::SubAgentInput(entry)
                        if self.tools.delegations[&entry].input_expanded =>
                    {
                        Some(anchor)
                    }
                    Disclosure::SubAgentAnswer(entry)
                        if self.tools.delegations[&entry].answer_expanded =>
                    {
                        Some(anchor)
                    }
                    _ => None,
                };
            }
            return;
        }
        toggle_transcript_message(
            &mut self.messages,
            area,
            &mut self.scroll_from_bottom,
            position,
        );
    }

    fn transcript_layout(&self, area: Rect) -> TranscriptLayout {
        if self.mode == Mode::Agent {
            TranscriptLayout::agent(
                &self.messages,
                &self.tools,
                &self.agent_name,
                self.color,
                area,
            )
        } else {
            TranscriptLayout::new(&self.messages, self.color, self.spinner, area)
        }
    }

    fn scroll_up(&mut self, lines: u16) {
        self.release_transcript_anchor();
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(lines);
    }

    fn scroll_down(&mut self, lines: u16) {
        self.release_transcript_anchor();
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(lines);
    }

    fn release_transcript_anchor(&mut self) {
        if let Some(anchor) = self.transcript_anchor.take() {
            let ([_, area, ..], _) = frame_areas(
                self.terminal.get_frame().area(),
                &self.composer,
                self.turn_metrics.as_ref(),
            );
            if let Some(scroll) = self
                .transcript_layout(transcript_inner(area))
                .anchored_scroll(anchor)
            {
                self.scroll_from_bottom = scroll;
            }
        }
    }

    fn draw(&mut self) -> anyhow::Result<()> {
        self.drain_logs();
        if self.copy_mode {
            return Ok(());
        }
        self.draw_current()
    }

    fn drain_logs(&mut self) {
        while let Ok(log) = self.log_capture.receiver.try_recv() {
            push_log_message(&mut self.messages, log);
            self.scroll_from_bottom = 0;
        }
    }

    fn draw_current(&mut self) -> anyhow::Result<()> {
        let color = self.color;
        let mode = self.mode;
        let agent_name = self.agent_name.clone();
        let user_id = self.user_id.clone();
        let model = self.model.clone();
        let subject = self.subject.clone();
        let cwd = self.cwd.clone();
        let state = self.state;
        let spinner = self.spinner;
        let messages = &self.messages;
        let composer = &self.composer;
        let attachments = &self.attachments;
        let file_browser = self.file_browser.as_ref();
        let scroll_from_bottom = self.scroll_from_bottom;
        let copy_mode = self.copy_mode;

        self.terminal.draw(|frame| {
            draw_frame(
                frame,
                ViewModel {
                    color,
                    mode,
                    agent_name: &agent_name,
                    user_id: user_id.as_deref(),
                    model: &model,
                    subject: &subject,
                    turn_metrics: self.turn_metrics.as_ref(),
                    cwd: &cwd,
                    state,
                    spinner,
                    messages,
                    tools: (mode == Mode::Agent).then_some(&self.tools),
                    composer,
                    attachments,
                    scroll_from_bottom,
                    transcript_anchor: self.transcript_anchor,
                    copy_mode,
                },
            );
            if let Some(browser) = file_browser {
                draw_file_browser(frame, browser, color);
            }
        })?;
        Ok(())
    }
}

impl Drop for TerminalUi {
    fn drop(&mut self) {
        self.drain_logs();
        let transcript = self
            .alternate_screen
            .then(|| plain_transcript(&self.messages));
        let _ = self.terminal.show_cursor();
        let _ = execute!(
            self.terminal.backend_mut(),
            DisableMouseCapture,
            DisableBracketedPaste,
            SetCursorStyle::DefaultUserShape
        );
        if self.keyboard_enhancement {
            let _ = execute!(self.terminal.backend_mut(), PopKeyboardEnhancementFlags);
        }
        if self.alternate_screen {
            let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        }
        let _ = disable_raw_mode();

        if let Some(transcript) = transcript
            && !transcript.is_empty()
        {
            let _ = writeln!(self.terminal.backend_mut(), "{transcript}");
            let _ = self.terminal.backend_mut().flush();
        }
    }
}

struct ViewModel<'a> {
    color: bool,
    mode: Mode,
    agent_name: &'a str,
    user_id: Option<&'a str>,
    model: &'a str,
    subject: &'a str,
    turn_metrics: Option<&'a ExecutionMetrics>,
    cwd: &'a str,
    state: RunState,
    spinner: usize,
    messages: &'a [Message],
    tools: Option<&'a ToolDisplay>,
    composer: &'a Composer,
    attachments: &'a [String],
    scroll_from_bottom: u16,
    transcript_anchor: Option<TranscriptAnchor>,
    copy_mode: bool,
}

fn frame_areas<'a>(
    area: Rect,
    composer: &'a Composer,
    metrics: Option<&ExecutionMetrics>,
) -> ([Rect; 6], ComposerLayout<'a>) {
    let composer_layout = composer.layout(area.width.saturating_sub(4));
    let composer_height = composer_layout.lines.len().min(6) as u16 + 2;
    let areas = Layout::vertical([
        Constraint::Length(if metrics.is_some() { 2 } else { 3 }),
        Constraint::Min(3),
        Constraint::Length(metrics.map_or(0, |metrics| {
            super::metrics::lines(metrics, area.width).len() as u16
        })),
        Constraint::Length(composer_height),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);
    (areas, composer_layout)
}

fn draw_frame(frame: &mut Frame<'_>, view: ViewModel<'_>) {
    let ([header, transcript, metrics, composer, attachments, footer], composer_layout) =
        frame_areas(frame.area(), view.composer, view.turn_metrics);

    draw_header(frame, header, &view);
    draw_transcript(frame, transcript, &view);
    if let Some(values) = view.turn_metrics {
        let lines: Vec<_> = super::metrics::lines(values, metrics.width)
            .into_iter()
            .map(Line::from)
            .collect();
        frame.render_widget(Paragraph::new(lines), metrics);
    }
    draw_composer(frame, composer, &view, &composer_layout);
    draw_attachments(frame, attachments, &view);
    draw_footer(frame, footer, &view);
}

fn draw_file_browser(frame: &mut Frame<'_>, browser: &FileBrowser, use_color: bool) {
    let frame_area = frame.area();
    let width = frame_area.width.saturating_sub(4).min(100);
    let height = frame_area.height.saturating_sub(2).min(24);
    let area = Rect::new(
        frame_area.x + frame_area.width.saturating_sub(width) / 2,
        frame_area.y + frame_area.height.saturating_sub(height) / 2,
        width,
        height,
    );
    if area.width < 4 || area.height < 4 {
        return;
    }

    let accent = color(use_color, Color::Cyan);
    let block = Block::default()
        .title(format!(
            " Attach images - {} ",
            browser.directory().display()
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(accent))
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    let sections = Layout::vertical([Constraint::Min(1), Constraint::Length(2)]).split(inner);
    let list_area = sections[0];
    let visible_rows = list_area.height as usize;
    let entries = browser.entries();
    let max_offset = entries.len().saturating_sub(visible_rows);
    let offset = browser
        .cursor()
        .saturating_sub(visible_rows / 2)
        .min(max_offset);

    let mut lines = Vec::new();
    if let Some(error) = browser.error() {
        lines.push(Line::from(Span::styled(
            format!("Cannot read directory: {error}"),
            Style::default().fg(color(use_color, Color::Red)),
        )));
    } else if entries.is_empty() {
        lines.push(Line::from(Span::styled(
            "No image files in this directory",
            Style::default().fg(color(use_color, Color::DarkGray)),
        )));
    } else {
        for (index, entry) in entries.iter().enumerate().skip(offset).take(visible_rows) {
            let marker = if entry.is_dir {
                "[D]"
            } else if browser.is_selected(&entry.path) {
                "[x]"
            } else {
                "[ ]"
            };
            let suffix = if entry.is_dir { "/" } else { "" };
            let style = if index == browser.cursor() {
                Style::default().fg(Color::Black).bg(accent).bold()
            } else if browser.is_selected(&entry.path) {
                Style::default().fg(accent)
            } else {
                Style::default()
            };
            lines.push(Line::from(Span::styled(
                format!("{marker} {}{suffix}", entry.name),
                style,
            )));
        }
    }

    let footer = Text::from(vec![
        Line::from(format!(
            "Selected: {}  Space toggle  Enter open/toggle",
            browser.selected_count()
        )),
        Line::from("A/Ctrl+Enter attach  Backspace parent  Esc cancel"),
    ]);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    frame.render_widget(Paragraph::new(lines), list_area);
    frame.render_widget(
        Paragraph::new(footer).style(Style::default().fg(color(use_color, Color::DarkGray))),
        sections[1],
    );
}

fn draw_header(frame: &mut Frame<'_>, area: Rect, view: &ViewModel<'_>) {
    let accent = color(view.color, Color::Cyan);
    let mut title = vec![Span::styled(
        " FAE ",
        Style::default().fg(Color::Black).bg(accent).bold(),
    )];
    match view.mode {
        Mode::Agent => {
            let label_style = Style::default().fg(color(view.color, Color::DarkGray));
            title.extend([
                Span::styled(" AGENT:", label_style),
                Span::raw(view.agent_name),
                Span::styled(" USER:", label_style),
                Span::raw(view.user_id.unwrap_or_default()),
                Span::styled(" SESSION:", label_style),
                Span::raw(view.subject),
            ]);
        }
        Mode::Workflow => {
            title.extend([
                Span::styled(" Workflow", Style::default().fg(accent).bold()),
                Span::raw(format!(" {}", view.subject)),
            ]);
        }
    }
    let title = Line::from(title);
    let details = Line::from(vec![
        Span::styled(
            " model ",
            Style::default().fg(color(view.color, Color::DarkGray)),
        ),
        Span::raw(view.model),
        Span::styled(
            " cwd ",
            Style::default().fg(color(view.color, Color::DarkGray)),
        ),
        Span::raw(view.cwd),
    ]);
    frame.render_widget(Paragraph::new(vec![title, details]), area);
}

fn draw_transcript(frame: &mut Frame<'_>, area: Rect, view: &ViewModel<'_>) {
    let area = transcript_inner(area);
    if view.messages.is_empty() {
        frame.render_widget(
            transcript_paragraph(vec![
                Line::default(),
                Line::from(Span::styled(
                    " Start by entering a task below.",
                    Style::default().fg(color(view.color, Color::DarkGray)),
                )),
            ]),
            area,
        );
        return;
    }
    let layout = if let Some(tools) = view.tools {
        TranscriptLayout::agent(view.messages, tools, view.agent_name, view.color, area)
    } else {
        TranscriptLayout::new(view.messages, view.color, view.spinner, area)
    };
    let scroll = view
        .transcript_anchor
        .and_then(|anchor| layout.anchored_scroll(anchor))
        .unwrap_or(view.scroll_from_bottom);
    layout.draw(frame, scroll);
}

fn transcript_inner(area: Rect) -> Rect {
    Rect::new(
        area.x.saturating_add(1),
        area.y,
        area.width.saturating_sub(2),
        area.height,
    )
}

fn transcript_paragraph(text: impl Into<Text<'static>>) -> Paragraph<'static> {
    Paragraph::new(text).wrap(Wrap { trim: false })
}

struct TranscriptEntry {
    paragraph: Paragraph<'static>,
    heading: Range<u16>,
    end: u16,
    offset: u16,
    disclosure: Option<(Disclosure, Range<u16>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Disclosure {
    Message(usize),
    Tools(usize),
    Call(usize),
    SubAgentInput(usize),
    SubAgentAnswer(usize),
}

#[derive(Clone, Copy)]
struct TranscriptAnchor {
    target: Disclosure,
    relative_row: u16,
}

const THINKING_ROWS: u16 = 5;

struct TranscriptLayout {
    entries: Vec<TranscriptEntry>,
    area: Rect,
}

impl TranscriptLayout {
    fn new(messages: &[Message], use_color: bool, pulse: usize, area: Rect) -> Self {
        let mut end = 0u16;
        let entries = messages
            .iter()
            .enumerate()
            .map(|(index, message)| {
                let start = end.saturating_add(u16::from(index > 0));
                let heading = message_heading_line(message, use_color, pulse);
                let heading_rows = wrapped_rows(&transcript_paragraph(heading.clone()), area.width);
                let heading_end = start.saturating_add(heading_rows);
                let mut lines = vec![heading];
                if message.shows_content() {
                    lines.extend(message_content_lines(message, use_color));
                }
                let paragraph = transcript_paragraph(lines);
                let rows = wrapped_rows(&paragraph, area.width);
                let rows = if message.visibility == ContentVisibility::Preview {
                    rows.min(heading_rows.saturating_add(TOOL_PREVIEW_ROWS))
                } else {
                    rows
                };
                end = start.saturating_add(rows);
                TranscriptEntry {
                    paragraph,
                    heading: start..heading_end,
                    end,
                    offset: 0,
                    disclosure: None,
                }
            })
            .collect();
        Self { entries, area }
    }

    fn agent(
        messages: &[Message],
        tools: &ToolDisplay,
        agent: &str,
        use_color: bool,
        area: Rect,
    ) -> Self {
        let mut layout = Self {
            entries: Vec::new(),
            area,
        };
        let mut children = HashMap::<usize, Vec<(usize, &Message)>>::new();
        for (index, message) in messages.iter().enumerate() {
            if let Some(entry) = message.sub_agent {
                children.entry(entry).or_default().push((index, message));
            }
        }
        let mut answers = HashMap::new();
        for (&entry, delegation) in &tools.delegations {
            let anchor = delegation.result_entry.or_else(|| {
                children
                    .get(&entry)?
                    .iter()
                    .rev()
                    .find(|(_, child)| child.kind == MessageKind::Assistant)?
                    .1
                    .entry
            });
            if let Some(anchor) = anchor {
                answers.insert(anchor, entry);
            }
        }
        let mut tint = false;
        for (index, message) in messages.iter().enumerate() {
            let gap = u16::from(!layout.entries.is_empty());
            if message.sub_agent.is_none()
                && let Some(entry) = message.entry
                && let Some(delegation) = tools.delegations.get(&entry)
            {
                let call = &tools.calls[delegation.call];
                let target = delegation.target.as_deref().unwrap_or("Agent");
                let label = disclosure_label(delegation.input_expanded);
                layout.add(
                    transcript_paragraph(tool_heading(
                        agent_title_span(
                            format!("{label} Sub Agent · {target}"),
                            Color::Yellow,
                            use_color,
                        ),
                        call.status,
                        use_color,
                        true,
                    )),
                    gap,
                    None,
                    Some((Disclosure::SubAgentInput(entry), 0)),
                );
                if delegation.input_expanded {
                    let input = call
                        .delegation_input()
                        .unwrap_or_else(|| "(input unavailable)".into());
                    layout.add(
                        transcript_paragraph(Text::raw(format!(
                            "  Input: {}",
                            input.replace('\n', "\n  ")
                        ))),
                        0,
                        None,
                        None,
                    );
                }
                layout.add_tools(message, tools, agent, use_color);
                for &(index, child) in children.get(&entry).into_iter().flatten() {
                    if child.kind == MessageKind::Reasoning {
                        layout.add_agent_message(index, child, agent, use_color, 0, &mut tint);
                    }
                }
            } else if message.sub_agent.is_none() && !message.kind.is_tool() {
                layout.add_agent_message(index, message, agent, use_color, gap, &mut tint);
                layout.add_tools(message, tools, agent, use_color);
            }
            if let Some(&entry) = message.entry.and_then(|entry| answers.get(&entry)) {
                let delegation = &tools.delegations[&entry];
                let call = &tools.calls[delegation.call];
                let target = delegation.target.as_deref().unwrap_or("Agent");
                let child_answers = children
                    .get(&entry)
                    .into_iter()
                    .flatten()
                    .filter(|(_, child)| child.kind == MessageKind::Assistant);
                let result = call.result.as_ref().filter(|result| !result.is_empty());
                if child_answers.clone().next().is_some() || result.is_some() {
                    let label = disclosure_label(delegation.answer_expanded);
                    let outputting = call.result.is_none()
                        && child_answers
                            .clone()
                            .any(|(_, child)| child.stream_id.is_some());
                    layout.add(
                        transcript_paragraph(agent_heading(
                            agent_title_span(
                                format!("{label} {target}: Assistant"),
                                Color::Yellow,
                                use_color,
                            ),
                            outputting.then_some(" (OUTPUTTING)"),
                            use_color,
                        )),
                        u16::from(!layout.entries.is_empty()),
                        None,
                        Some((Disclosure::SubAgentAnswer(entry), 0)),
                    );
                    if delegation.answer_expanded {
                        let mut lines: Vec<_> = child_answers
                            .flat_map(|(_, child)| message_content_lines(child, use_color))
                            .collect();
                        if lines.is_empty()
                            && let Some(result) = result
                        {
                            let mut answer = Message::new(MessageKind::Assistant, "", result, None);
                            answer.render_markdown =
                                matches!(call.status, Status::Completed | Status::Success);
                            lines = message_content_lines(&answer, use_color);
                        }
                        layout.add(transcript_paragraph(lines), 0, None, None);
                    }
                }
            }
        }
        layout
    }

    fn add_agent_message(
        &mut self,
        index: usize,
        message: &Message,
        agent: &str,
        use_color: bool,
        gap: u16,
        tint: &mut bool,
    ) {
        let disclosure = message
            .is_collapsible()
            .then_some((Disclosure::Message(index), 0));
        match message.kind {
            MessageKind::User => {
                if !message.steer {
                    *tint = !*tint;
                }
                let heading = Line::from(Span::styled(
                    format!("> {}", user_title(agent)),
                    heading_style(NOTICE_HEADING, use_color),
                ));
                let lines = std::iter::once(heading).chain(
                    message
                        .content
                        .split('\n')
                        .map(|line| Line::from(format!(" {line}"))),
                );
                let mut paragraph = transcript_paragraph(lines.collect::<Vec<_>>());
                if use_color {
                    paragraph = paragraph.style(Style::default().fg(Color::White).bg(if *tint {
                        Color::Rgb(42, 44, 48)
                    } else {
                        Color::Rgb(38, 48, 62)
                    }));
                }
                self.add(paragraph, gap, None, None);
            }
            MessageKind::Reasoning => {
                let heading = if message.shows_content() {
                    "[-] Thinking"
                } else {
                    "[+] Thinking"
                };
                self.add(
                    transcript_paragraph(agent_heading(
                        agent_title_span(heading.to_owned(), Color::Yellow, use_color),
                        message.stream_id.is_some().then_some(" OUTPUTTING"),
                        use_color,
                    )),
                    gap,
                    None,
                    disclosure,
                );
                if message.shows_content() {
                    self.add(
                        transcript_paragraph(message_content_lines(message, use_color)),
                        0,
                        Some(THINKING_ROWS),
                        None,
                    );
                }
            }
            MessageKind::Assistant => {
                let name = message.title.strip_suffix(": Assistant");
                let heading = match name {
                    Some(name) if name == agent => "* Assistant".to_owned(),
                    Some(name) => format!("* Assistant · {name}"),
                    None => message_heading(message),
                };
                let mut lines = vec![agent_heading(
                    agent_title_span(heading, Color::Green, use_color),
                    message.stream_id.is_some().then_some(" OUTPUTTING"),
                    use_color,
                )];
                lines.extend(message_content_lines(message, use_color));
                self.add(transcript_paragraph(lines), gap, None, None);
            }
            _ => {
                let mut lines = vec![message_heading_line(message, use_color, 0)];
                if message.shows_content() {
                    lines.extend(message_content_lines(message, use_color));
                }
                self.add(transcript_paragraph(lines), gap, None, disclosure);
            }
        }
    }

    fn add_tools(&mut self, message: &Message, tools: &ToolDisplay, agent: &str, use_color: bool) {
        let Some(entry) = message.entry else { return };
        let Some(list) = tools.lists.get(&entry) else {
            return;
        };
        let delegation = tools.delegations.get(&entry);
        let indent = u16::min(
            u16::from(delegation.is_some()) * 2,
            self.area.width.saturating_sub(3),
        );
        let name = |call: &Call| {
            let owner = delegation
                .and_then(|delegation| delegation.target.as_deref())
                .or_else(|| {
                    (!call.agent.is_empty() && call.agent != agent).then_some(call.agent.as_str())
                });
            match owner {
                Some(owner) => format!("{owner} · {}", call.name()),
                None => call.name().to_owned(),
            }
        };
        let recent = &tools.calls[list.recent];
        let summary = format!(
            "{:space$}{} Tools {} · Recent：{}",
            "",
            disclosure_label(list.expanded),
            list.calls.len(),
            name(recent),
            space = usize::from(indent)
        );
        let summary = if delegation.is_none() {
            agent_title_span(summary, Color::Yellow, use_color)
        } else {
            Span::raw(summary)
        };
        self.add(
            transcript_paragraph(tool_heading(
                summary,
                recent.status,
                use_color,
                delegation.is_some(),
            )),
            u16::from(message.kind == MessageKind::User),
            None,
            Some((Disclosure::Tools(entry), indent)),
        );
        if list.expanded {
            let indent = u16::min(indent + 2, self.area.width.saturating_sub(3));
            for &index in &list.calls {
                let call = &tools.calls[index];
                let name = name(call);
                self.add(
                    transcript_paragraph(tool_heading(
                        Span::raw(format!(
                            "{:space$}{} {name}",
                            "",
                            disclosure_label(call.expanded),
                            space = usize::from(indent)
                        )),
                        call.status,
                        use_color,
                        delegation.is_some(),
                    )),
                    0,
                    None,
                    Some((Disclosure::Call(index), indent)),
                );
                if call.expanded {
                    self.add(transcript_paragraph(tool_details(call)), 0, None, None);
                }
            }
        }
    }

    fn add(
        &mut self,
        paragraph: Paragraph<'static>,
        gap: u16,
        tail: Option<u16>,
        disclosure: Option<(Disclosure, u16)>,
    ) {
        let rows = wrapped_rows(&paragraph, self.area.width);
        if rows == 0 {
            return;
        }
        let start = self
            .entries
            .last()
            .map_or(0, |entry| entry.end)
            .saturating_add(gap);
        let height = tail.map_or(rows, |tail| rows.min(tail));
        let disclosure = disclosure.map(|(target, column)| {
            (
                target,
                column..column.saturating_add(3).min(self.area.width),
            )
        });
        self.entries.push(TranscriptEntry {
            paragraph,
            heading: start..start.saturating_add(1),
            end: start.saturating_add(height),
            offset: rows - height,
            disclosure,
        });
    }

    fn disclosure_at(
        &self,
        scroll_from_bottom: u16,
        position: Position,
    ) -> Option<(Disclosure, u16)> {
        if !self.area.contains(position) {
            return None;
        }
        let row = self
            .scroll(scroll_from_bottom)
            .saturating_add(position.y - self.area.y);
        let column = position.x - self.area.x;
        self.entries.iter().find_map(|entry| {
            let (target, columns) = entry.disclosure.as_ref()?;
            (entry.heading.contains(&row) && columns.contains(&column)).then_some((*target, row))
        })
    }

    fn heading_for(&self, target: Disclosure) -> Option<u16> {
        self.entries.iter().find_map(|entry| {
            (entry.disclosure.as_ref()?.0 == target).then_some(entry.heading.start)
        })
    }

    fn anchored_scroll(&self, anchor: TranscriptAnchor) -> Option<u16> {
        let heading = self.heading_for(anchor.target)?;
        let relative_row = anchor.relative_row.min(self.area.height.saturating_sub(1));
        Some(
            self.scroll_limit()
                .saturating_sub(heading.saturating_sub(relative_row)),
        )
    }

    fn scroll_limit(&self) -> u16 {
        self.entries
            .last()
            .map_or(0, |entry| entry.end.saturating_sub(self.area.height))
    }

    fn scroll(&self, scroll_from_bottom: u16) -> u16 {
        self.scroll_limit().saturating_sub(scroll_from_bottom)
    }

    fn draw(self, frame: &mut Frame<'_>, scroll_from_bottom: u16) {
        let top = self.scroll(scroll_from_bottom);
        let bottom = top.saturating_add(self.area.height);
        for entry in self.entries {
            let start = entry.heading.start.max(top);
            let end = entry.end.min(bottom);
            if start < end {
                let area = Rect::new(
                    self.area.x,
                    self.area.y + (start - top),
                    self.area.width,
                    end - start,
                );
                frame.render_widget(
                    entry
                        .paragraph
                        .scroll((entry.offset.saturating_add(start - entry.heading.start), 0)),
                    area,
                );
            }
        }
    }

    fn message_at_position(&self, scroll_from_bottom: u16, position: Position) -> Option<usize> {
        if !self.area.contains(position) {
            return None;
        }
        let clicked_line = self
            .scroll(scroll_from_bottom)
            .saturating_add(position.y - self.area.y);
        self.entries
            .iter()
            .position(|entry| entry.heading.contains(&clicked_line))
    }
}

fn disclosure_label(expanded: bool) -> &'static str {
    if expanded { "[-]" } else { "[+]" }
}

fn agent_title_span(heading: String, tint: Color, use_color: bool) -> Span<'static> {
    Span::styled(heading, Style::default().fg(color(use_color, tint)))
}

fn agent_heading(
    heading: Span<'static>,
    streaming_label: Option<&'static str>,
    use_color: bool,
) -> Line<'static> {
    match streaming_label {
        Some(label) => Line::from(vec![
            heading,
            Span::styled(label, Style::default().fg(color(use_color, Color::Cyan))),
        ]),
        None => Line::from(heading),
    }
}

fn tool_heading(
    heading: Span<'static>,
    status: Status,
    use_color: bool,
    sub_agent: bool,
) -> Line<'static> {
    let tint = match status {
        Status::Running => Color::Yellow,
        Status::Success => Color::Green,
        Status::Failed => Color::Red,
        Status::Cancelled => Color::Magenta,
        Status::Completed => Color::Gray,
    };
    let (open, close) = if sub_agent {
        (" (", ")")
    } else {
        ("（", "）")
    };
    Line::from(vec![
        heading,
        Span::styled(
            format!("{open}{}{close}", status.label()),
            Style::default().fg(color(use_color, tint)),
        ),
    ])
}

fn tool_details(call: &Call) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut append = |label: &str, text: &str| {
        for (index, line) in pretty_json_text(text).split('\n').enumerate() {
            let label = if index == 0 { label } else { " " };
            lines.push(Line::from(format!("      {label}{line}")));
        }
    };
    if let Some(arguments) = &call.arguments {
        append("Arguments: ", arguments);
    }
    for progress in &call.progress {
        append("Progress: ", progress);
    }
    if let Some(result) = &call.result {
        append("Result: ", result);
    }
    lines
}

fn toggle_transcript_message(
    messages: &mut [Message],
    area: Rect,
    scroll_from_bottom: &mut u16,
    position: Position,
) {
    if !area.contains(position) {
        return;
    }
    let layout = TranscriptLayout::new(messages, false, 0, area);
    let Some(index) = layout.message_at_position(*scroll_from_bottom, position) else {
        return;
    };
    let message = &mut messages[index];
    message.toggle_content();
    if message.kind.is_tool() && message.is_collapsible() {
        let heading_start = layout.entries[index].heading.start;
        let updated = TranscriptLayout::new(messages, false, 0, area);
        // Keep the disclosure reachable even when the expanded details fill the viewport.
        *scroll_from_bottom =
            updated.scroll_limit() - updated.scroll(*scroll_from_bottom).min(heading_start);
    }
}

fn toggle_agent_transcript(
    messages: &mut [Message],
    tools: &mut ToolDisplay,
    agent: &str,
    area: Rect,
    scroll_from_bottom: &mut u16,
    position: Position,
) -> Option<TranscriptAnchor> {
    let layout = TranscriptLayout::agent(messages, tools, agent, false, area);
    let (target, _) = layout.disclosure_at(*scroll_from_bottom, position)?;
    let relative_row = position.y - area.y;
    match target {
        Disclosure::Message(index) => messages[index].toggle_content(),
        Disclosure::Tools(entry) => {
            let list = tools.lists.get_mut(&entry).expect("visible list");
            list.expanded = !list.expanded;
        }
        Disclosure::Call(index) => tools.calls[index].expanded ^= true,
        Disclosure::SubAgentInput(entry) => {
            tools
                .delegations
                .get_mut(&entry)
                .expect("visible delegation")
                .input_expanded ^= true;
        }
        Disclosure::SubAgentAnswer(entry) => {
            tools
                .delegations
                .get_mut(&entry)
                .expect("visible delegation")
                .answer_expanded ^= true;
        }
    }
    let updated = TranscriptLayout::agent(messages, tools, agent, false, area);
    let anchor = TranscriptAnchor {
        target,
        relative_row,
    };
    if let Some(scroll) = updated.anchored_scroll(anchor) {
        *scroll_from_bottom = scroll;
    }
    Some(anchor)
}

fn wrapped_rows(paragraph: &Paragraph<'_>, width: u16) -> u16 {
    paragraph.line_count(width).min(u16::MAX as usize) as u16
}

fn draw_composer(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &ViewModel<'_>,
    layout: &ComposerLayout<'_>,
) {
    let accent = color(view.color, Color::Cyan);
    let editable = matches!(view.state, RunState::Idle | RunState::Failed)
        || view.state == RunState::Running && view.mode == Mode::Agent;
    let (title, border, notice) = match view.state {
        RunState::Idle => (
            " Message ",
            accent,
            view.composer
                .text
                .is_empty()
                .then(|| "Ask FAE to work in this repository".to_string()),
        ),
        RunState::Running => (
            if view.mode == Mode::Agent {
                " Steer "
            } else {
                " Working "
            },
            color(view.color, Color::Yellow),
            if view.mode == Mode::Agent {
                view.composer.text.is_empty().then(|| {
                    format!(
                        "{} Running... /steer <message> or /stop",
                        SPINNER[view.spinner % SPINNER.len()]
                    )
                })
            } else {
                view.composer
                    .text
                    .is_empty()
                    .then(|| format!("{} Running... /stop", SPINNER[view.spinner % SPINNER.len()]))
            },
        ),
        RunState::Completed => (
            " Done ",
            color(view.color, Color::Green),
            Some("Press Enter to close".to_string()),
        ),
        RunState::Failed => (" Message ", color(view.color, Color::Red), None),
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border))
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    let scroll = layout.vertical_scroll(inner.height);
    let paragraph = if let Some(notice) = notice {
        let style = if editable {
            Style::default().fg(color(view.color, Color::DarkGray))
        } else {
            Style::default()
        };
        Paragraph::new(notice)
            .style(style)
            .wrap(Wrap { trim: false })
    } else {
        let lines = layout.lines.iter().skip(scroll).take(inner.height.into());
        Paragraph::new(Text::from_iter(lines.map(|line| Line::raw(*line))))
    };
    frame.render_widget(paragraph.block(block), area);

    if !view.copy_mode
        && editable
        && layout.cursor_column < inner.width
        && let Some(row) = layout.cursor_row.checked_sub(scroll)
        && row < usize::from(inner.height)
    {
        frame.set_cursor_position(Position::new(
            inner.x + layout.cursor_column,
            inner.y + row as u16,
        ));
    }
}

fn draw_footer(frame: &mut Frame<'_>, area: Rect, view: &ViewModel<'_>) {
    let hint = if view.copy_mode {
        " COPY MODE  Drag to select  Use terminal copy shortcut  F2/Esc resume "
    } else {
        match view.state {
            RunState::Running => " Enter send  Esc leave  F2 copy  Wheel/PgUp/PgDn scroll ",
            RunState::Completed => " Enter close  F2 copy  Wheel/PgUp/PgDn scroll ",
            _ => {
                " Enter send  Shift+Enter newline  Ctrl+O attach  F2 copy  PgUp/PgDn scroll  Ctrl+C quit "
            }
        }
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            hint,
            Style::default().fg(color(view.color, Color::DarkGray)),
        ))),
        area,
    );
}

fn draw_attachments(frame: &mut Frame<'_>, area: Rect, view: &ViewModel<'_>) {
    let enabled =
        matches!(view.state, RunState::Idle | RunState::Failed) && view.mode == Mode::Agent;
    let button_color = if enabled {
        color(view.color, Color::Cyan)
    } else {
        color(view.color, Color::DarkGray)
    };
    let mut spans = vec![
        Span::styled(" + ", Style::default().fg(button_color).bold()),
        Span::styled("Add image", Style::default().fg(button_color)),
    ];
    if !view.attachments.is_empty() {
        spans.push(Span::styled(
            IMAGES_LABEL,
            Style::default().fg(color(view.color, Color::DarkGray)),
        ));
        for (index, attachment) in view.attachments.iter().enumerate() {
            if index > 0 {
                spans.push(Span::styled(
                    ", ",
                    Style::default().fg(color(view.color, Color::DarkGray)),
                ));
            }
            spans.push(Span::raw(attachment_name(attachment).to_string()));
            spans.push(Span::styled(
                REMOVE_IMAGE_LABEL,
                Style::default().fg(if enabled {
                    color(view.color, Color::Red)
                } else {
                    color(view.color, Color::DarkGray)
                }),
            ));
        }
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn attachment_name(attachment: &str) -> &str {
    Path::new(attachment)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(attachment)
}

fn attachment_remove_index(attachments: &[String], column: u16) -> Option<usize> {
    let mut offset = ADD_IMAGE_LABEL.width() + IMAGES_LABEL.width();
    for (index, attachment) in attachments.iter().enumerate() {
        if index > 0 {
            offset += 2;
        }
        offset += attachment_name(attachment).width();
        let remove_start = offset + 1;
        let remove_end = offset + REMOVE_IMAGE_LABEL.width();
        if (remove_start..remove_end).contains(&(column as usize)) {
            return Some(index);
        }
        offset = remove_end;
    }
    None
}

fn heading_style((foreground, modifier): (Color, Modifier), use_color: bool) -> Style {
    Style::default()
        .fg(color(use_color, foreground))
        .add_modifier(modifier)
}

fn message_heading_line(message: &Message, use_color: bool, pulse: usize) -> Line<'static> {
    let style = match message.kind {
        MessageKind::User => (Color::Cyan, Modifier::BOLD),
        MessageKind::Assistant => (Color::Green, Modifier::BOLD),
        MessageKind::Reasoning => (Color::DarkGray, Modifier::ITALIC),
        MessageKind::ToolCall | MessageKind::Tool => (Color::Yellow, Modifier::BOLD),
        MessageKind::Workflow => (Color::Green, Modifier::BOLD),
        MessageKind::Notice => NOTICE_HEADING,
        MessageKind::System => (Color::DarkGray, Modifier::DIM),
        MessageKind::Help => (Color::White, Modifier::empty()),
        MessageKind::LogOutput => (Color::Gray, Modifier::empty()),
        MessageKind::LogError | MessageKind::Error => (Color::Red, Modifier::BOLD),
    };
    let mut spans = vec![Span::styled(
        message_heading(message),
        heading_style(style, use_color),
    )];
    if message.stream_id.is_some() {
        spans.extend(output_status_spans(use_color, pulse));
    }
    Line::from(spans)
}

#[derive(Clone, Copy)]
struct AssistantMarkdownStyle {
    use_color: bool,
}

impl StyleSheet for AssistantMarkdownStyle {
    fn heading(&self, level: u8) -> Style {
        let style = Style::default()
            .fg(color(self.use_color, Color::Green))
            .add_modifier(Modifier::BOLD);
        if level == 1 {
            style.add_modifier(Modifier::UNDERLINED)
        } else {
            style
        }
    }

    fn code(&self) -> Style {
        if self.use_color {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default().add_modifier(Modifier::REVERSED)
        }
    }

    fn link(&self) -> Style {
        Style::default()
            .fg(color(self.use_color, Color::Cyan))
            .add_modifier(Modifier::UNDERLINED)
    }

    fn blockquote(&self) -> Style {
        Style::default()
            .fg(color(self.use_color, Color::DarkGray))
            .add_modifier(Modifier::ITALIC)
    }

    fn heading_meta(&self) -> Style {
        Style::default().add_modifier(Modifier::DIM)
    }

    fn metadata_block(&self) -> Style {
        Style::default().fg(color(self.use_color, Color::Yellow))
    }

    fn html(&self) -> Style {
        Style::default().add_modifier(Modifier::DIM)
    }

    fn math_inline(&self) -> Style {
        Style::default()
            .fg(color(self.use_color, Color::Magenta))
            .add_modifier(Modifier::ITALIC)
    }

    fn math_display(&self) -> Style {
        Style::default().fg(color(self.use_color, Color::Magenta))
    }

    fn alert(&self, kind: AlertKind) -> Style {
        let alert_color = match kind {
            AlertKind::Note => Color::Blue,
            AlertKind::Tip => Color::Green,
            AlertKind::Important => Color::Magenta,
            AlertKind::Warning => Color::Yellow,
            AlertKind::Caution => Color::Red,
        };
        Style::default().fg(color(self.use_color, alert_color))
    }

    fn alert_icon(&self, _kind: AlertKind) -> &str {
        "!"
    }

    fn table_header(&self) -> Style {
        Style::default()
            .fg(color(self.use_color, Color::Cyan))
            .add_modifier(Modifier::BOLD)
    }

    fn table_border(&self) -> Style {
        Style::default().fg(color(self.use_color, Color::DarkGray))
    }
}

fn message_content_lines(message: &Message, use_color: bool) -> Vec<Line<'static>> {
    if message.kind == MessageKind::Assistant && message.render_markdown {
        let options = MarkdownOptions::new(AssistantMarkdownStyle { use_color });
        let mut text = from_str_with_options(&message.content, &options);
        for line in &mut text.lines {
            line.spans.insert(0, Span::raw(" "));
        }
        text.lines
            .into_iter()
            .map(|line| Line {
                spans: line
                    .spans
                    .into_iter()
                    .map(|span| Span::styled(span.content.into_owned(), span.style))
                    .collect(),
                style: line.style,
                alignment: line.alignment,
            })
            .collect()
    } else {
        let content_color = match message.kind {
            MessageKind::Help => Some(Color::White),
            MessageKind::LogOutput => Some(Color::Gray),
            MessageKind::LogError => Some(Color::Red),
            _ => None,
        };
        message
            .content
            .lines()
            .take(if message.visibility == ContentVisibility::Preview {
                usize::from(TOOL_PREVIEW_ROWS)
            } else {
                usize::MAX
            })
            .map(|content_line| {
                let content = format!(" {content_line}");
                match content_color {
                    Some(value) => Line::from(Span::styled(
                        content,
                        Style::default().fg(color(use_color, value)),
                    )),
                    None => Line::from(content),
                }
            })
            .collect()
    }
}

fn output_status_spans(use_color: bool, tick: usize) -> Vec<Span<'static>> {
    let head = tick % OUTPUT_ANIMATION_STEPS;
    let mut spans = Vec::with_capacity(OUTPUT_STATUS.len() + 1);
    spans.push(Span::raw(" "));
    for (index, character) in OUTPUT_STATUS.chars().enumerate() {
        let style = match head.checked_sub(index) {
            Some(0) => Style::default()
                .fg(color(use_color, Color::Yellow))
                .add_modifier(Modifier::BOLD),
            Some(1) => Style::default().fg(color(use_color, Color::White)),
            Some(2) => Style::default().fg(color(use_color, Color::Gray)),
            _ => Style::default()
                .fg(color(use_color, Color::DarkGray))
                .add_modifier(Modifier::DIM),
        };
        spans.push(Span::styled(character.to_string(), style));
    }
    spans
}

fn color(enabled: bool, value: Color) -> Color {
    if enabled { value } else { Color::Reset }
}

fn push_log_message(messages: &mut Vec<Message>, log: CapturedLog) {
    let preview = log
        .content
        .chars()
        .take(LOG_PREVIEW_CHARS)
        .collect::<String>();
    let kind = match log.kind {
        LogKind::Output => MessageKind::LogOutput,
        LogKind::Error => MessageKind::LogError,
    };
    messages.push(Message::new(
        kind,
        format!("LOG: {preview}"),
        log.content,
        None,
    ));
}

fn apply_output_delta(
    messages: &mut Vec<Message>,
    output_receipts: &mut std::collections::HashSet<String>,
    delta: &fae_agent::protocol::OutputDelta,
    agent_name: &str,
) -> anyhow::Result<()> {
    use fae_agent::protocol::{ContentBlock, OutputSource};
    let stream_id = format!(
        "{}:{}:{}",
        delta.execution_id, delta.invocation_id, delta.output_id
    );
    if matches!(
        delta.source,
        OutputSource::Plugin { .. } | OutputSource::PluginResult { .. } | OutputSource::Runtime
    ) && !output_receipts.insert(stream_id.clone())
    {
        return Ok(());
    }
    if let Some(notice) = delta
        .compression_event()
        .and_then(|event| compression_notice(agent_name, event))
    {
        for message in messages.iter_mut() {
            message.stream_id = None;
        }
        messages.push(notice);
        return Ok(());
    }
    for block in &delta.content {
        match block {
            ContentBlock::Text { text } if delta.source == OutputSource::Model => {
                append_stream_message(
                    messages,
                    MessageKind::Assistant,
                    &agent_title(agent_name, "Assistant"),
                    stream_id.clone(),
                    text.clone(),
                );
            }
            ContentBlock::Json { value } if matches!(delta.source, OutputSource::Tool { .. }) => {
                let OutputSource::Tool { tool_name } = &delta.source else {
                    unreachable!()
                };
                let event: fae_agent::SessionEventData = serde_json::from_value(value.clone())?;
                if let Some(message) =
                    tool_transcript_message(agent_name, tool_name.as_deref(), event)
                {
                    for prior in messages.iter_mut() {
                        prior.stream_id = None;
                    }
                    messages.push(message);
                }
            }
            _ => {
                for message in messages.iter_mut() {
                    message.stream_id = None;
                }
                let title = match &delta.source {
                    OutputSource::Plugin { plugin_id }
                    | OutputSource::PluginResult { plugin_id } => {
                        agent_title(agent_name, &format!("Plugin {plugin_id}"))
                    }
                    _ => agent_title(agent_name, "Output"),
                };
                let text = match block {
                    ContentBlock::Text { text } => text.clone(),
                    ContentBlock::Json { value } => pretty_value(value),
                    ContentBlock::Resource { resource } => resource.uri.clone(),
                };
                let is_result = matches!(delta.source, OutputSource::PluginResult { .. });
                let kind = if is_result {
                    MessageKind::Assistant
                } else {
                    MessageKind::System
                };
                let mut message = Message::new(kind, title, text, None);
                message.render_markdown = is_result;
                messages.push(message);
            }
        }
    }
    Ok(())
}

fn compression_notice(agent: &str, event: SessionEventData) -> Option<Message> {
    let (label, content) = match event {
        SessionEventData::CompressionStarted {
            estimated_tokens,
            trigger_compression_size,
        } => (
            "Compressing context",
            format!("Estimated tokens: {estimated_tokens}, trigger: {trigger_compression_size}"),
        ),
        SessionEventData::CompressionCompleted { content } => ("Context compressed", content),
        _ => return None,
    };
    Some(Message::new(
        MessageKind::Notice,
        agent_title(agent, label),
        content,
        None,
    ))
}

fn tool_transcript_message(
    agent: &str,
    tool: Option<&str>,
    event: SessionEventData,
) -> Option<Message> {
    let tool = tool
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("tool");
    let (kind, label, content) = match event {
        SessionEventData::ToolCall { arguments, .. } => {
            (MessageKind::ToolCall, "Called", arguments)
        }
        SessionEventData::ToolOutput {
            output, completed, ..
        } => (
            MessageKind::Tool,
            if completed { "Completed" } else { "Running" },
            output,
        ),
        _ => return None,
    };
    Some(Message::new(
        kind,
        agent_title(agent, &format!("{label} {tool}")),
        pretty_json_text(&content),
        None,
    ))
}

fn append_stream_message(
    messages: &mut Vec<Message>,
    kind: MessageKind,
    title: &str,
    stream_id: String,
    content: String,
) {
    if let Some(message) = messages
        .iter_mut()
        .rev()
        .find(|message| message.kind == kind && message.stream_id.as_ref() == Some(&stream_id))
    {
        message.content.push_str(&content);
    } else {
        for message in messages.iter_mut() {
            message.stream_id = None;
        }
        messages.push(Message::new(kind, title, content, Some(stream_id)));
    }
}

fn buffer_child_stream_message(
    child_streams: &mut HashMap<String, Vec<BufferedMessage>>,
    run_id: String,
    kind: MessageKind,
    title: String,
    content: String,
) {
    let streams = child_streams.entry(run_id).or_default();
    if let Some(message) = streams.last_mut()
        && message.kind == kind
    {
        message.content.push_str(&content);
    } else {
        streams.push(BufferedMessage {
            kind,
            title,
            content,
        });
    }
}

fn flush_child_stream_messages(
    child_streams: &mut HashMap<String, Vec<BufferedMessage>>,
    messages: &mut Vec<Message>,
    run_id: &str,
    completed_assistant: Option<(String, String)>,
) {
    for buffered in child_streams.remove(run_id).unwrap_or_default() {
        if completed_assistant.is_some() && buffered.kind == MessageKind::Assistant {
            continue;
        }
        let mut message = Message::new(buffered.kind, buffered.title, buffered.content, None);
        message.render_markdown = buffered.kind == MessageKind::Assistant;
        messages.push(message);
    }
    if let Some((title, content)) = completed_assistant
        && !content.is_empty()
    {
        let mut message = Message::new(MessageKind::Assistant, title, content, None);
        message.render_markdown = true;
        messages.push(message);
    }
}

fn agent_title(agent_name: &str, title: &str) -> String {
    format!("{agent_name}: {title}")
}

fn user_title(agent_name: &str) -> String {
    format!("You -> {agent_name}")
}

fn finalize_assistant_message(messages: &mut Vec<Message>, title: &str, content: String) {
    if let Some(message) = messages
        .iter_mut()
        .rev()
        .find(|message| message.kind == MessageKind::Assistant && message.title == title)
    {
        message.stream_id = None;
        if !content.is_empty() && message.content != content {
            message.content = content;
        }
        message.render_markdown = true;
    } else if !content.is_empty() {
        let mut message = Message::new(MessageKind::Assistant, title, content, None);
        message.render_markdown = true;
        messages.push(message);
    }
}

fn finalize_execution_messages(messages: &mut [Message]) {
    for message in messages {
        message.stream_id = None;
        if message.kind == MessageKind::Assistant {
            message.render_markdown = true;
        }
    }
}

fn pretty_json_text(text: &str) -> String {
    serde_json::from_str::<Value>(text)
        .map(|value| pretty_value(&value))
        .unwrap_or_else(|_| text.to_string())
}

fn pretty_value(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn compact_value(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}

fn display_cwd() -> String {
    std::env::current_dir()
        .unwrap_or_else(|_| Path::new(".").to_path_buf())
        .display()
        .to_string()
}

#[cfg(test)]
mod tests {
    use fae_agent::{SessionEvent, SessionEventData};
    use ratatui::{
        Terminal,
        backend::{Backend, TestBackend},
    };

    use super::*;

    fn transcript_text(messages: &[Message], use_color: bool, pulse: usize) -> Text<'static> {
        let mut lines = Vec::new();
        for (index, message) in messages.iter().enumerate() {
            if index > 0 {
                lines.push(Line::default());
            }
            lines.push(message_heading_line(message, use_color, pulse));
            if message.shows_content() {
                lines.extend(message_content_lines(message, use_color));
            }
        }
        Text::from(lines)
    }

    #[test]
    fn agent_transcript_disclosures_share_the_rendered_layout() {
        use fae_agent::protocol::{OutputDelta, OutputSource};
        const AGENT: &str = "agent";
        let area = Rect::new(0, 0, 42, 16);
        let body = "short\n".repeat(6) + "last word ".repeat(22).as_str() + "TAIL";
        let mut messages = vec![Message::new(MessageKind::Reasoning, "Thinking", body, None)];
        messages[0].entry = Some(0);
        let execution = ExecutionId::new("exec").unwrap();
        let mut tools = ToolDisplay::default();
        tools.user(&execution, 0);
        let delta = OutputDelta {
            execution_id: execution,
            invocation_id: fae_agent::InvocationId::new("inv").unwrap(),
            source: OutputSource::Tool {
                tool_name: Some("read_file".into()),
            },
            output_id: "call".into(),
            content: vec![],
        };
        for event in [
            SessionEventData::ToolCall {
                call_id: "call".into(),
                arguments: "secret arguments".into(),
            },
            SessionEventData::ToolOutput {
                call_id: "call".into(),
                output: "secret result\n".repeat(24),
                completed: true,
            },
        ] {
            tools.tool(&delta, AGENT, &event);
        }

        let render = |area: Rect, messages: &[Message], tools: &ToolDisplay, scroll| {
            let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
            terminal
                .draw(|frame| {
                    TranscriptLayout::agent(messages, tools, AGENT, false, area).draw(frame, scroll)
                })
                .unwrap();
            (0..area.height)
                .map(|y| {
                    (0..area.width)
                        .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
        };
        let click = |target,
                     col,
                     area: Rect,
                     messages: &mut [Message],
                     tools: &mut ToolDisplay,
                     scroll: &mut u16| {
            let layout = TranscriptLayout::agent(messages, tools, AGENT, false, area);
            let row = layout.heading_for(target).unwrap() - layout.scroll(*scroll);
            toggle_agent_transcript(
                messages,
                tools,
                AGENT,
                area,
                scroll,
                Position::new(col, row),
            )
        };

        let mut scroll = 0;
        let closed = render(area, &messages, &tools, scroll);
        assert!(closed[0].starts_with("[+] Thinking"));
        assert!(closed[1].starts_with("[+] Tools 1 ·"), "{closed:?}");
        let closed = closed.join("\n");
        assert!(
            closed.contains("Recent：")
                && closed.contains("read_file")
                && closed.contains("COMPLETED"),
            "{closed}"
        );
        assert!(!closed.contains("secret"));
        assert!(
            click(
                Disclosure::Message(0),
                6,
                area,
                &mut messages,
                &mut tools,
                &mut scroll,
            )
            .is_none()
        );
        assert!(
            !messages[0].shows_content(),
            "label itself is not the button"
        );
        let _ = click(
            Disclosure::Message(0),
            0,
            area,
            &mut messages,
            &mut tools,
            &mut scroll,
        );
        let expanded = render(area, &messages, &tools, scroll);
        assert!(expanded[5].contains("TAIL"));
        assert!(expanded[6].starts_with("[+] Tools"));
        assert!(!expanded.join("\n").contains("short"));

        let _ = click(
            Disclosure::Tools(0),
            0,
            area,
            &mut messages,
            &mut tools,
            &mut scroll,
        );
        assert!(
            !render(area, &messages, &tools, scroll)
                .join("\n")
                .contains("secret")
        );
        let anchor = click(
            Disclosure::Call(0),
            2,
            area,
            &mut messages,
            &mut tools,
            &mut scroll,
        )
        .unwrap();
        assert!(scroll > 0);
        let layout = TranscriptLayout::agent(&messages, &tools, AGENT, false, area);
        let tool_row = layout.heading_for(Disclosure::Call(0)).unwrap() - layout.scroll(scroll);
        let details = render(area, &messages, &tools, scroll);
        assert!(details[usize::from(tool_row)].starts_with("  [-] read_file"));
        assert!(details.join("\n").contains("secret arguments"));
        tools.tool(
            &delta,
            AGENT,
            &SessionEventData::ToolOutput {
                call_id: "call".into(),
                output: "updated result\n".repeat(48),
                completed: true,
            },
        );
        let layout = TranscriptLayout::agent(&messages, &tools, AGENT, false, area);
        scroll = layout.anchored_scroll(anchor).unwrap();
        assert_eq!(
            layout
                .disclosure_at(scroll, Position::new(2, tool_row))
                .map(|hit| hit.0),
            Some(Disclosure::Call(0))
        );
        let _ = click(
            Disclosure::Tools(0),
            0,
            area,
            &mut messages,
            &mut tools,
            &mut scroll,
        );
        let _ = click(
            Disclosure::Tools(0),
            0,
            area,
            &mut messages,
            &mut tools,
            &mut scroll,
        );
        assert!(tools.calls[0].expanded);

        let narrow = Rect::new(0, 0, 12, 16);
        let narrow_layout = TranscriptLayout::agent(&messages, &tools, AGENT, false, narrow);
        let narrowing_scroll = narrow_layout.scroll_limit();
        let lines = render(narrow, &messages, &tools, narrowing_scroll);
        assert!(lines[5].contains("TAIL"));
        assert!(lines[6].starts_with("[-] Tools"));
        assert!(narrow_layout.heading_for(Disclosure::Call(0)).unwrap() > 7);

        // With no preceding model text, the tool summary belongs to the user input.
        messages[0].kind = MessageKind::User;
        messages[0].content = "first line\nlast line".into();
        tools.lists.get_mut(&0).unwrap().expanded = false;
        let direct_tool = render(area, &messages, &tools, 0);
        assert_eq!(direct_tool[2].trim(), "last line");
        assert!(direct_tool[3].trim().is_empty());
        assert!(direct_tool[4].starts_with("[+] Tools"));
        let layout = TranscriptLayout::agent(&messages, &tools, AGENT, false, area);
        assert!(layout.disclosure_at(0, Position::new(0, 3)).is_none());
        assert_eq!(
            layout
                .disclosure_at(0, Position::new(0, 4))
                .map(|hit| hit.0),
            Some(Disclosure::Tools(0))
        );

        tools.calls[0].name = Some("execute_command".into());
        let area = Rect::new(0, 0, 64, 8);
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        let layout = TranscriptLayout::agent(&messages, &tools, AGENT, true, area);
        let drawn = terminal.draw(|frame| layout.draw(frame, 0)).unwrap();
        let row = 4;
        let title = "[+] Tools 1 · Recent：execute_command";
        let status_column = title.width() as u16;
        assert_eq!(drawn.buffer[(0, row)].fg, Color::Yellow);
        assert_eq!(drawn.buffer[(status_column - 1, row)].fg, Color::Yellow);
        assert_eq!(drawn.buffer[(status_column, row)].fg, Color::Gray);
        assert_eq!(drawn.buffer[(status_column + 2, row)].fg, Color::Gray);
    }

    #[test]
    fn sub_agent_input_and_answer_start_collapsed_and_toggle_independently() {
        for name in ["agent", "session"] {
            verify_sub_agent_entry(name, true);
            verify_sub_agent_entry(name, false);
        }
    }

    fn verify_sub_agent_entry(name: &str, has_task: bool) {
        use fae_agent::protocol::{OutputDelta, OutputSource};
        use fae_agent::{
            InvocationId, InvocationKind, InvocationStatus, InvocationView, PlanInstanceId, TaskId,
        };

        let execution = ExecutionId::new("exec").unwrap();
        let invocation = |name| InvocationId::new(name).unwrap();
        let task = TaskId::new("delegate").unwrap();
        let area = Rect::new(0, 0, 58, 24);
        let mut messages = vec![Message::new(
            MessageKind::ToolCall,
            "Called agent",
            "",
            None,
        )];
        let mut tools = ToolDisplay::default();
        let call = OutputDelta {
            execution_id: execution.clone(),
            invocation_id: invocation("parent"),
            output_id: "call".into(),
            source: OutputSource::Tool {
                tool_name: Some(name.into()),
            },
            content: vec![],
        };
        let index = tools
            .tool(
                &call,
                "parent",
                &SessionEventData::ToolCall {
                    call_id: "call".into(),
                    arguments: if name == "session" {
                        r#"{"operation":"run","agent_id":"worker","input":[{"type":"text","text":"private input"},{"type":"resource","resource":{"uri":"data:image/png;base64,AAAA","media_type":"image/png"}}]}"#
                    } else { r#"{"agent_id":"worker","input":"private input"}"# }.into(),
                },
            )
            .unwrap();
        let task_id = has_task.then(|| task.clone());
        let message = messages.pop().unwrap();
        let entry = tools.delegation(&mut messages, &call, index, task_id);
        messages.push(Message { entry, ..message });
        let views = [
            ("parent", None, InvocationKind::Plan, "parent", None),
            (
                "tool",
                Some("parent"),
                InvocationKind::Runtime,
                "parent",
                Some(task),
            ),
            ("child", Some("tool"), InvocationKind::Plan, "worker", None),
            (
                "model",
                Some("child"),
                InvocationKind::Runtime,
                "worker",
                None,
            ),
        ];
        for (id, parent, kind, agent, task_id) in views {
            // An older service can also replay deltas before ancestry is restored.
            if !has_task && id == "tool" {
                continue;
            }
            tools.invocation(
                &mut messages,
                &execution,
                &InvocationView {
                    invocation_id: invocation(id),
                    parent_invocation_id: parent.map(invocation),
                    kind,
                    plan_id: PlanInstanceId::new("plan").unwrap(),
                    task_id,
                    runtime_id: None,
                    agent_id: Some(agent.into()),
                    workflow_id: None,
                    node_id: None,
                    model: None,
                    status: InvocationStatus::Running,
                },
            );
        }
        tools.model(
            &mut messages,
            &OutputDelta {
                execution_id: execution.clone(),
                invocation_id: invocation("model"),
                source: OutputSource::Model,
                output_id: "answer".into(),
                content: vec![],
            },
            MessageKind::Assistant,
            "worker: Assistant",
            "first line\nsecond line\nthird line\nfourth line\nfifth line\nsixth line\nlast line",
        );
        tools
            .tool(
                &OutputDelta {
                    execution_id: execution.clone(),
                    invocation_id: invocation("child"),
                    source: OutputSource::Tool {
                        tool_name: Some("list_directory".into()),
                    },
                    output_id: "list".into(),
                    content: vec![],
                },
                "worker",
                &SessionEventData::ToolOutput {
                    call_id: "list".into(),
                    output: r#"{"isError":false}"#.into(),
                    completed: true,
                },
            )
            .unwrap();
        if !has_task {
            assert_eq!(messages[1].sub_agent, None);
            assert!(tools.lists.contains_key(&1));
            tools.invocation(
                &mut messages,
                &execution,
                &InvocationView {
                    invocation_id: invocation("tool"),
                    parent_invocation_id: Some(invocation("parent")),
                    kind: InvocationKind::Runtime,
                    plan_id: PlanInstanceId::new("plan").unwrap(),
                    task_id: Some(TaskId::new("delegate").unwrap()),
                    runtime_id: None,
                    agent_id: Some("parent".into()),
                    workflow_id: None,
                    node_id: None,
                    model: None,
                    status: InvocationStatus::Running,
                },
            );
        }
        assert_eq!(messages[1].sub_agent, Some(0));
        assert_eq!(tools.lists.len(), 1);
        assert_eq!(tools.lists[&0].calls, [1]);
        messages.push(Message::new(
            MessageKind::System,
            "While the worker runs",
            "",
            None,
        ));
        let render = |messages: &[Message], tools: &ToolDisplay, scroll| {
            let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
            terminal
                .draw(|frame| {
                    TranscriptLayout::agent(messages, tools, "parent", false, area)
                        .draw(frame, scroll)
                })
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };
        let streaming = render(&messages, &tools, 0);
        assert!(streaming.contains("[+] worker: Assistant (OUTPUTTING)"));
        assert!(!streaming.contains("first line"));
        stop_model_output(&mut messages);
        assert!(!render(&messages, &tools, 0).contains("OUTPUTTING"));

        let result = SessionEventData::ToolOutput {
            call_id: "call".into(),
            output: "fallback answer".into(),
            completed: true,
        };
        let index = tools.tool(&call, "parent", &result).unwrap();
        let entry = tools.delegation(&mut messages, &call, index, None);
        let mut message = tool_transcript_message("parent", Some(name), result).unwrap();
        message.entry = entry;
        messages.push(message);
        let mut scroll = 0;
        let click =
            |messages: &mut [Message], tools: &mut ToolDisplay, scroll: &mut u16, position| {
                toggle_agent_transcript(messages, tools, "parent", area, scroll, position).unwrap();
            };
        let initial = render(&messages, &tools, scroll);
        assert!(initial.contains("[+] Sub Agent · worker (COMPLETED)"));
        assert!(initial.contains("[+] Tools 1 · Recent"));
        assert!(initial.contains("worker · list_directory (SUCCESS)"));
        assert!(
            initial.find("While the worker runs").unwrap()
                < initial.find("[+] worker: Assistant").unwrap()
        );
        assert_eq!(initial.matches("worker: Assistant").count(), 1);
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        let layout = TranscriptLayout::agent(&messages, &tools, "parent", true, area);
        let answer_row = layout.heading_for(Disclosure::SubAgentAnswer(0)).unwrap();
        let drawn = terminal.draw(|frame| layout.draw(frame, 0)).unwrap();
        let delegate_title_width = "[+] Sub Agent · worker".width() as u16;
        assert_eq!(drawn.buffer[(0, 0)].fg, Color::Yellow);
        assert_eq!(
            drawn.buffer[(delegate_title_width - 1, 0)].fg,
            Color::Yellow
        );
        assert_eq!(drawn.buffer[(delegate_title_width + 2, 0)].fg, Color::Gray);
        assert_eq!(drawn.buffer[(0, answer_row)].fg, Color::Yellow);
        for hidden in [
            "private input",
            "first line",
            "last line",
            "fallback answer",
        ] {
            assert!(!initial.contains(hidden));
        }
        click(&mut messages, &mut tools, &mut scroll, Position::new(0, 0));
        let input = render(&messages, &tools, scroll);
        assert!(input.contains("[-] Sub Agent · worker"));
        assert!(input.contains("Input: private input"));
        if name == "session" {
            assert!(input.contains("[image/png]"));
            assert!(!input.contains("base64"));
        }
        assert!(input.contains("[+] worker: Assistant") && !input.contains("last line"));
        let layout = TranscriptLayout::agent(&messages, &tools, "parent", false, area);
        let heading = layout.heading_for(Disclosure::SubAgentAnswer(0)).unwrap();
        let position = Position::new(0, heading);
        click(&mut messages, &mut tools, &mut scroll, position);
        let full = render(&messages, &tools, scroll);
        assert!(full.contains("[-] worker: Assistant"));
        assert!(full.contains("first line") && full.contains("last line"));
        assert!(full.contains("Input: private input") && !full.contains("fallback answer"));
        click(&mut messages, &mut tools, &mut scroll, position);
        assert_eq!(render(&messages, &tools, scroll), input);
        click(&mut messages, &mut tools, &mut scroll, Position::new(0, 0));
        assert_eq!(render(&messages, &tools, scroll), initial);
        click(&mut messages, &mut tools, &mut scroll, Position::new(2, 1));
        let calls = render(&messages, &tools, scroll);
        assert!(calls.contains("[+] worker · list_directory (SUCCESS)"));
        assert!(!calls.contains("private input") && !calls.contains("last line"));
    }

    #[test]
    fn agent_user_background_uses_the_round_color_across_wraps_and_steering() {
        let area = Rect::new(0, 0, 20, 18);
        let mut messages = vec![
            Message::new(
                MessageKind::User,
                "You",
                "第一轮输入有折行继续在下一行\nmore",
                None,
            ),
            Message::new(MessageKind::User, "Steer", "add context", None),
            Message::new(MessageKind::User, "You", "next round", None),
            Message::new(MessageKind::Assistant, "agent: Assistant", "done", None),
            Message::new(MessageKind::Notice, "Session cleaned", "", None),
        ];
        messages[1].steer = true;
        let tools = ToolDisplay::default();
        let mut tty = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        let layout = TranscriptLayout::agent(&messages, &tools, "agent", true, area);
        let rows: Vec<_> = layout
            .entries
            .iter()
            .map(|entry| entry.heading.start..entry.end)
            .collect();
        let drawn = tty.draw(|frame| layout.draw(frame, 0)).unwrap();
        let buf = drawn.buffer;
        let first = buf[(0, 0)].bg;
        let notice = &buf[(0, rows[4].start)];
        assert_eq!(notice.fg, Color::Blue);
        assert!(notice.modifier.contains(Modifier::BOLD));
        for range in &rows[..3] {
            let heading: String = (0..14).map(|x| buf[(x, range.start)].symbol()).collect();
            assert_eq!(heading, "> You -> agent");
            assert_eq!(buf[(0, range.start)].fg, notice.fg);
            assert_eq!(buf[(0, range.start)].modifier, notice.modifier);
            assert_eq!(buf[(0, range.start + 1)].symbol(), " ");
        }
        assert_eq!(buf[(1, 1)].symbol(), "第");
        assert_eq!(buf[(1, 1)].fg, Color::White);
        assert_ne!(first, Color::Reset);
        assert!(
            rows[0].len() > 3,
            "input includes a wrapped line and an explicit newline"
        );
        for row in rows[0].clone().chain(rows[1].clone()) {
            for column in 0..area.width {
                assert_eq!(buf[(column, row)].bg, first, "background in row {row}");
            }
        }
        assert_ne!(buf[(area.width - 1, rows[2].start)].bg, first);
        assert_ne!(buf[(area.width - 1, rows[2].start)].bg, Color::Reset);
        let assistant = rows[3].start;
        let heading: String = (0..11).map(|x| buf[(x, assistant)].symbol()).collect();
        assert_eq!(heading, "* Assistant");
        assert_eq!(buf[(0, assistant)].fg, Color::Green);
    }

    #[test]
    fn composer_edits_unicode_at_character_boundaries() {
        let mut composer = Composer::default();
        composer.insert("a你");
        composer.move_left();
        composer.backspace();
        composer.insert("b");

        assert_eq!(composer.text, "b你");
        assert_eq!(composer.cursor, 1);
    }

    #[test]
    fn composer_scroll_follows_cursor_and_allows_scrolling_back() {
        let mut composer = Composer::default();
        composer.insert("one\ntwo\nthree\nfour\nfive\nsix\nseven\neight");

        assert_eq!(composer.layout(40).vertical_scroll(6), 2);

        composer.scroll_up(1, 2);
        assert_eq!(composer.layout(40).vertical_scroll(6), 1);

        composer.insert("!");
        assert_eq!(composer.layout(40).vertical_scroll(6), 2);
    }

    fn render_test_composer(terminal: &mut Terminal<TestBackend>, composer: &Composer) -> Rect {
        let mut area = Rect::default();
        terminal
            .draw(|frame| {
                let (areas, layout) = frame_areas(frame.area(), composer, None);
                area = areas[3];
                draw_composer(
                    frame,
                    area,
                    &ViewModel {
                        color: false,
                        mode: Mode::Agent,
                        agent_name: "agent",
                        user_id: Some("user"),
                        model: "model",
                        subject: "session",
                        turn_metrics: None,
                        cwd: "/workspace",
                        state: RunState::Idle,
                        spinner: 0,
                        messages: &[],
                        tools: None,
                        composer,
                        attachments: &[],
                        scroll_from_bottom: 0,
                        transcript_anchor: None,
                        copy_mode: false,
                    },
                    &layout,
                );
            })
            .unwrap();
        area
    }

    #[test]
    fn composer_renders_wrapped_lines_after_reaching_max_height() {
        let backend = TestBackend::new(60, 16);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut composer = Composer::default();
        let input = format!("FIRST{}LAST", ".".repeat(56 * 7 - 5));
        composer.insert(&input);

        let area = render_test_composer(&mut terminal, &composer);
        assert_eq!(area.height, 8);
        let content = terminal.backend().to_string();
        assert!(content.contains("LAST"));
        assert!(!content.contains("FIRST"));

        composer.scroll_up(MOUSE_SCROLL_LINES, 2);
        render_test_composer(&mut terminal, &composer);
        let content = terminal.backend().to_string();
        assert!(content.contains("FIRST"));
        assert!(!content.contains("LAST"));
        assert_eq!(composer.take().as_deref(), Some(input.as_str()));
    }

    #[test]
    fn composer_wraps_wide_text_and_keeps_the_caret_inside_the_box() {
        let mut terminal = Terminal::new(TestBackend::new(16, 16)).unwrap();
        let mut composer = Composer::default();
        composer.insert("123456789你x");

        let area = render_test_composer(&mut terminal, &composer);
        assert_eq!(area.height, 4);
        assert_eq!(
            terminal.backend_mut().get_cursor_position().unwrap(),
            Position::new(area.x + 2, area.y + 2),
        );

        composer.insert("123456789ab👩‍💻z\nlast");
        let area = render_test_composer(&mut terminal, &composer);
        assert_eq!(area.height, 6);
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(area.x + 11, area.y + 1)].symbol(), "你");
        assert_eq!(buffer[(area.x + 2, area.y + 2)].symbol(), "1");
        assert_eq!(buffer[(area.x + 2, area.y + 3)].symbol(), "👩‍💻");
        assert_eq!(buffer[(area.x + 2, area.y + 4)].symbol(), "l");
        assert_eq!(
            terminal.backend_mut().get_cursor_position().unwrap(),
            Position::new(area.x + 6, area.y + 4),
        );
    }

    #[test]
    fn steer_command_requires_fixed_prefix_and_content() {
        assert_eq!(
            parse_steer("/steer  use the new constraint"),
            Some("use the new constraint")
        );
        assert_eq!(parse_steer("/steer\nsecond line"), Some("second line"));
        assert_eq!(parse_steer("/steer"), None);
        assert_eq!(parse_steer("/steering elsewhere"), None);
        assert_eq!(parse_steer(" /steer too late"), None);
    }

    #[test]
    fn running_stop_command_is_distinct_from_steering_and_interrupting() {
        assert_eq!(parse_running_command("/stop"), RunningAction::Stop);
        assert_eq!(parse_running_command(" /stop\n"), RunningAction::Stop);
        for input in ["/stop now", "/stopping", "/stop\nextra"] {
            assert_eq!(parse_running_command(input), RunningAction::InvalidSteer);
        }
        assert_eq!(
            parse_running_command("/steer /stop"),
            RunningAction::Steer("/stop".into())
        );
    }

    #[test]
    fn streaming_chunks_merge_into_one_message() {
        let mut messages = Vec::new();
        append_stream_message(
            &mut messages,
            MessageKind::Assistant,
            "Assistant",
            "stream".to_string(),
            "hel".to_string(),
        );
        append_stream_message(
            &mut messages,
            MessageKind::Assistant,
            "Assistant",
            "stream".to_string(),
            "lo".to_string(),
        );

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "hello");
    }

    #[test]
    fn captured_log_does_not_split_active_stream() {
        let mut messages = Vec::new();
        append_stream_message(
            &mut messages,
            MessageKind::Assistant,
            "Assistant",
            "stream".to_string(),
            "hel".to_string(),
        );
        push_log_message(
            &mut messages,
            CapturedLog {
                kind: LogKind::Error,
                content: "request failed, retrying".to_string(),
            },
        );
        append_stream_message(
            &mut messages,
            MessageKind::Assistant,
            "Assistant",
            "stream".to_string(),
            "lo".to_string(),
        );

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "hello");
        assert_eq!(messages[0].stream_id.as_deref(), Some("stream"));
        assert_eq!(messages[1].kind, MessageKind::LogError);
    }

    #[test]
    fn log_message_uses_configured_character_preview_and_full_content() {
        let mut messages = Vec::new();
        let content = "界".repeat(LOG_PREVIEW_CHARS + 1);
        push_log_message(
            &mut messages,
            CapturedLog {
                kind: LogKind::Output,
                content: content.clone(),
            },
        );

        assert_eq!(
            messages[0].title,
            format!("LOG: {}", "界".repeat(LOG_PREVIEW_CHARS))
        );
        assert_eq!(messages[0].content, content);
        assert!(messages[0].is_collapsible());
    }

    #[test]
    fn wd_log_error_ansi_is_detected_before_stripping() {
        let content = "\u{1b}[7;31m[ERROR wd_log] failed\u{1b}[0m";

        assert_eq!(
            captured_log_kind(LogStream::Stdout, content),
            LogKind::Error
        );
        assert_eq!(
            captured_log_kind(LogStream::Stderr, "plain error"),
            LogKind::Error
        );
        assert_eq!(strip_ansi(content), "[ERROR wd_log] failed");
    }

    #[test]
    fn captured_log_streams_use_distinct_colors() {
        let messages = vec![
            Message::new(MessageKind::LogOutput, "LOG: output", "output", None),
            Message::new(MessageKind::LogError, "LOG: error", "error", None),
        ];

        let rendered = transcript_text(&messages, true, 0);
        let output_content = message_content_lines(&messages[0], true);
        let error_content = message_content_lines(&messages[1], true);

        assert_eq!(rendered.lines[0].spans[0].style.fg, Some(Color::Gray));
        assert_eq!(rendered.lines[2].spans[0].style.fg, Some(Color::Red));
        assert_eq!(output_content[0].spans[0].style.fg, Some(Color::Gray));
        assert_eq!(error_content[0].spans[0].style.fg, Some(Color::Red));
    }

    #[test]
    fn ansi_sequences_are_removed_from_captured_logs() {
        assert_eq!(
            strip_ansi("\u{1b}[7;31m[ERROR] failed\u{1b}[0m"),
            "[ERROR] failed"
        );
    }

    #[test]
    fn child_assistant_streams_are_buffered_and_isolated_by_run() {
        let mut child_streams = HashMap::new();
        let mut messages = Vec::new();
        buffer_child_stream_message(
            &mut child_streams,
            "researcher:1".to_string(),
            MessageKind::Assistant,
            "researcher: Assistant".to_string(),
            "par".to_string(),
        );
        buffer_child_stream_message(
            &mut child_streams,
            "reviewer:1".to_string(),
            MessageKind::Assistant,
            "reviewer: Assistant".to_string(),
            "dra".to_string(),
        );
        buffer_child_stream_message(
            &mut child_streams,
            "researcher:1".to_string(),
            MessageKind::Assistant,
            "researcher: Assistant".to_string(),
            "tial".to_string(),
        );

        assert!(messages.is_empty());
        flush_child_stream_messages(
            &mut child_streams,
            &mut messages,
            "reviewer:1",
            Some(("reviewer: Assistant".to_string(), "draft".to_string())),
        );
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].title, "reviewer: Assistant");
        assert_eq!(messages[0].content, "draft");
        assert!(child_streams.contains_key("researcher:1"));

        flush_child_stream_messages(
            &mut child_streams,
            &mut messages,
            "researcher:1",
            Some(("researcher: Assistant".to_string(), "partial".to_string())),
        );
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].title, "researcher: Assistant");
        assert_eq!(messages[1].content, "partial");
        assert!(messages.iter().all(|message| message.stream_id.is_none()));
    }

    #[test]
    fn plugin_results_render_like_model_answers_and_deduplicate_replays() {
        use fae_agent::protocol::{ContentBlock, OutputDelta, OutputSource};
        let mut messages = Vec::new();
        let mut receipts = std::collections::HashSet::new();
        let mut delta = OutputDelta {
            execution_id: fae_agent::ExecutionId::new("execution").unwrap(),
            invocation_id: fae_agent::InvocationId::new("invocation").unwrap(),
            output_id: "result".into(),
            source: OutputSource::PluginResult {
                plugin_id: "byte_agent_plan".into(),
            },
            content: vec![ContentBlock::Text {
                text: "**模型列表**".into(),
            }],
        };
        apply_output_delta(&mut messages, &mut receipts, &delta, "fae").unwrap();
        apply_output_delta(&mut messages, &mut receipts, &delta, "fae").unwrap();

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].kind, MessageKind::Assistant);
        assert_eq!(messages[0].title, "fae: Plugin byte_agent_plan");
        assert_eq!(messages[0].visibility, ContentVisibility::Expanded);
        assert!(messages[0].render_markdown);
        assert!(messages[0].stream_id.is_none());
        let heading = &transcript_text(&messages, true, 0).lines[0].spans[0];
        assert_eq!(heading.style.fg, Some(Color::Green));
        assert!(heading.style.add_modifier.contains(Modifier::BOLD));
        assert!(!heading.content.contains("[+]"));
        assert_eq!(
            message_content_lines(&messages[0], false)[0].to_string(),
            " 模型列表"
        );

        delta.execution_id = fae_agent::ExecutionId::new("next-execution").unwrap();
        apply_output_delta(&mut messages, &mut receipts, &delta, "fae").unwrap();
        assert_eq!(messages.len(), 2);
        delta.output_id = "progress".into();
        delta.source = OutputSource::Plugin {
            plugin_id: "byte_agent_plan".into(),
        };
        apply_output_delta(&mut messages, &mut receipts, &delta, "fae").unwrap();
        assert_eq!(messages[2].kind, MessageKind::System);
        assert_eq!(messages[2].title, "fae: Plugin byte_agent_plan");
        assert_eq!(messages[2].visibility, ContentVisibility::Hidden);
        assert!(!messages[2].render_markdown);
    }

    #[test]
    fn output_headings_use_names_and_streams_keep_invocation_identity() {
        use fae_agent::protocol::{ContentBlock, OutputDelta, OutputSource};
        let mut messages = Vec::new();
        let mut receipts = std::collections::HashSet::new();
        let mut delta = OutputDelta {
            execution_id: fae_agent::ExecutionId::new("execution").unwrap(),
            invocation_id: fae_agent::InvocationId::new("9a4173db-0481-48fe-9977-6bc5179227b3")
                .unwrap(),
            output_id: "response".into(),
            source: OutputSource::Model,
            content: vec![ContentBlock::Text {
                text: "first".into(),
            }],
        };
        apply_output_delta(&mut messages, &mut receipts, &delta, "researcher").unwrap();
        apply_output_delta(&mut messages, &mut receipts, &delta, "researcher").unwrap();
        assert_eq!(messages[0].title, "researcher: Assistant");
        assert_eq!(messages[0].content, "firstfirst");
        delta.invocation_id =
            fae_agent::InvocationId::new("25e40fd1-8a78-498b-9c16-6cbfafe0ed73").unwrap();
        apply_output_delta(&mut messages, &mut receipts, &delta, "researcher").unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].title, "researcher: Assistant");
        assert_eq!(messages[1].content, "first");

        delta.source = OutputSource::Tool {
            tool_name: Some("shell".into()),
        };
        for (event, expected, kind, visibility) in [
            (
                SessionEventData::ToolCall {
                    call_id: "call".into(),
                    arguments: r#"{"cmd":"pwd"}"#.into(),
                },
                "Called shell",
                MessageKind::ToolCall,
                ContentVisibility::Preview,
            ),
            (
                SessionEventData::ToolOutput {
                    call_id: "call".into(),
                    output: "working".into(),
                    completed: false,
                },
                "Running shell",
                MessageKind::Tool,
                ContentVisibility::Hidden,
            ),
            (
                SessionEventData::ToolOutput {
                    call_id: "call".into(),
                    output: "/workspace".into(),
                    completed: true,
                },
                "Completed shell",
                MessageKind::Tool,
                ContentVisibility::Hidden,
            ),
        ] {
            delta.content = vec![ContentBlock::Json {
                value: serde_json::to_value(event).unwrap(),
            }];
            apply_output_delta(&mut messages, &mut receipts, &delta, "researcher").unwrap();
            let message = messages.last().unwrap();
            assert_eq!(message.kind, kind);
            assert_eq!(message.visibility, visibility);
            assert_eq!(message.title, format!("researcher: {expected}"));
        }
        delta.source = serde_json::from_value(serde_json::json!({"kind": "tool"})).unwrap();
        apply_output_delta(&mut messages, &mut receipts, &delta, "fae").unwrap();
        assert_eq!(messages.last().unwrap().title, "fae: Completed tool");
        let transcript = super::super::render::plain_transcript(&messages);
        assert!(!transcript.contains("9a4173db"));
        assert!(!transcript.contains("25e40fd1"));
    }

    #[test]
    fn execution_completion_removes_output_status_and_preserves_content() {
        let mut messages = Vec::new();
        append_stream_message(
            &mut messages,
            MessageKind::Assistant,
            "Assistant [invocation]",
            "execution:invocation:response".into(),
            "**你好**".into(),
        );
        assert!(
            message_heading_line(&messages[0], false, 0)
                .to_string()
                .contains(OUTPUT_STATUS)
        );

        finalize_execution_messages(&mut messages);

        assert!(
            !message_heading_line(&messages[0], false, 0)
                .to_string()
                .contains(OUTPUT_STATUS)
        );
        assert_eq!(messages[0].content, "**你好**");
        assert!(messages[0].render_markdown);
        assert_eq!(
            message_content_lines(&messages[0], false)[0].to_string(),
            " 你好"
        );

        append_stream_message(
            &mut messages,
            MessageKind::Assistant,
            "Assistant [next-invocation]",
            "next-execution:next-invocation:response".into(),
            "下一轮".into(),
        );
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "**你好**");
        assert!(
            !message_heading_line(&messages[0], false, 0)
                .to_string()
                .contains(OUTPUT_STATUS)
        );
        assert!(
            message_heading_line(&messages[1], false, 0)
                .to_string()
                .contains(OUTPUT_STATUS)
        );
    }

    #[test]
    fn execution_completion_finalizes_all_branches_without_changing_plugin_notifications() {
        let mut messages = vec![
            Message::new(
                MessageKind::Assistant,
                "Assistant [first]",
                "**first**",
                None,
            ),
            Message::new(MessageKind::System, "Plugin progress", "任务进度", None),
            Message::new(
                MessageKind::Assistant,
                "Assistant [second]",
                "partial",
                Some("execution:second:response".into()),
            ),
        ];

        finalize_execution_messages(&mut messages);

        assert!(messages.iter().all(|message| message.stream_id.is_none()));
        assert!(messages[0].render_markdown);
        assert!(messages[2].render_markdown);
        assert_eq!(messages[2].content, "partial");
        assert_eq!(messages[1].content, "任务进度");
        assert!(!messages[1].render_markdown);
    }

    #[test]
    fn final_assistant_output_is_rendered_as_markdown() {
        let mut messages = Vec::new();
        append_stream_message(
            &mut messages,
            MessageKind::Assistant,
            "Assistant",
            "stream".to_string(),
            "**partial**".to_string(),
        );

        let streaming = message_content_lines(&messages[0], false);
        assert_eq!(streaming[0].to_string(), " **partial**");

        finalize_assistant_message(&mut messages, "Assistant", "**final**".to_string());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "**final**");
        assert_eq!(messages[0].stream_id, None);
        assert!(messages[0].render_markdown);
        let rendered = message_content_lines(&messages[0], false);
        assert_eq!(rendered[0].to_string(), " final");
        assert!(
            rendered[0].spans[1]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn final_assistant_output_renders_markdown_blocks() {
        let mut messages = vec![Message::new(
            MessageKind::Assistant,
            "Assistant",
            "",
            Some("stream".to_string()),
        )];
        finalize_assistant_message(
            &mut messages,
            "Assistant",
            "# Result\n\n- first\n- second\n\n`cargo check`".to_string(),
        );

        let rendered = message_content_lines(&messages[0], true);
        let content = rendered
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(content.contains("# Result"));
        assert!(content.contains("- first"));
        assert!(content.contains("cargo check"));
        assert!(
            rendered
                .iter()
                .flat_map(|line| &line.spans)
                .any(|span| span.style.fg == Some(Color::Yellow))
        );
    }

    #[test]
    fn reasoning_details_are_collapsed_by_default() {
        let reasoning = Message::new(MessageKind::Reasoning, "Thinking", "details", None);
        let assistant = Message::new(MessageKind::Assistant, "Assistant", "Answer", None);

        assert!(reasoning.is_collapsible());
        assert_eq!(reasoning.visibility, ContentVisibility::Hidden);
        assert!(!reasoning.shows_content());
        assert_eq!(assistant.visibility, ContentVisibility::Expanded);
        assert!(assistant.shows_content());
    }

    #[test]
    fn help_is_white_and_always_visible_without_disclosure() {
        let mut help = Message::new(MessageKind::Help, "/status", "/session new\n/exit", None);
        assert!(!help.is_collapsible());
        help.visibility = ContentVisibility::Hidden;

        assert_eq!(message_heading(&help), "- /status");
        for (use_color, expected_color) in [(true, Color::White), (false, Color::Reset)] {
            let rendered = transcript_text(std::slice::from_ref(&help), use_color, 0);
            let lines: Vec<_> = rendered.lines.iter().map(ToString::to_string).collect();
            assert_eq!(lines, ["- /status", " /session new", " /exit"]);
            for span in rendered.lines.iter().flat_map(|line| &line.spans) {
                assert_eq!(span.style.fg, Some(expected_color));
                assert!(span.style.add_modifier.is_empty());
            }
        }
    }

    #[test]
    fn ordinary_output_that_mentions_help_keeps_its_style() {
        let messages = [
            Message::new(MessageKind::System, "/help", "status details", None),
            Message::new(MessageKind::Tool, "/session -h", "tool details", None),
        ];
        assert!(messages.iter().all(Message::is_collapsible));

        let rendered = transcript_text(&messages, true, 0);
        assert_eq!(rendered.lines.len(), 3);
        let system = &rendered.lines[0].spans[0];
        assert_eq!(system.content, "[+] - /help");
        assert_eq!(system.style.fg, Some(Color::DarkGray));
        assert!(system.style.add_modifier.contains(Modifier::DIM));
        let tool = &rendered.lines[2].spans[0];
        assert_eq!(tool.content, "[+] $ /session -h");
        assert_eq!(tool.style.fg, Some(Color::Yellow));
        assert!(tool.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn compression_deltas_render_blue_notices_once() {
        use fae_agent::protocol::{ContentBlock, OutputDelta, OutputSource};

        let delta = |id: &str, event: SessionEventData| OutputDelta {
            execution_id: ExecutionId::new("execution").unwrap(),
            invocation_id: fae_agent::InvocationId::new("invocation").unwrap(),
            output_id: id.into(),
            source: OutputSource::Runtime,
            content: vec![ContentBlock::Json {
                value: serde_json::to_value(event).unwrap(),
            }],
        };
        let started = delta(
            "start",
            SessionEventData::CompressionStarted {
                estimated_tokens: 8_120,
                trigger_compression_size: 8_000,
            },
        );
        let completed = delta(
            "completed",
            SessionEventData::CompressionCompleted {
                content: "Summary of the earlier conversation.".into(),
            },
        );
        let mut messages = Vec::new();
        let mut receipts = Default::default();
        for delta in [&started, &completed, &started, &completed] {
            apply_output_delta(&mut messages, &mut receipts, delta, "fae").unwrap();
        }

        assert_eq!(messages.len(), 2);
        let plain = plain_transcript(&messages);
        assert!(plain.contains("fae: Compressing context\n Estimated tokens: 8120, trigger: 8000"));
        assert!(plain.contains("fae: Context compressed\n Summary of the earlier conversation."));
        let rendered = transcript_text(&messages, true, 0);
        assert_eq!(rendered.lines[0].spans[0].style.fg, Some(Color::Blue));
    }

    #[test]
    fn collapsed_details_are_hidden_and_output_status_is_visible() {
        let messages = vec![Message::new(
            MessageKind::Reasoning,
            "Thinking",
            "private details",
            Some("stream".to_string()),
        )];

        let text = transcript_text(&messages, false, 0);
        let rendered = text
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");

        assert!(rendered.contains("[+] - Thinking Outputting..."));
        assert!(!rendered.contains("private details"));
    }

    #[test]
    fn output_status_highlight_moves_from_left_to_right() {
        let first_frame = output_status_spans(true, 0);
        let fourth_frame = output_status_spans(true, 3);

        assert_eq!(first_frame[1].style.fg, Some(Color::Yellow));
        assert_eq!(fourth_frame[1].style.fg, Some(Color::DarkGray));
        assert_eq!(fourth_frame[4].style.fg, Some(Color::Yellow));
    }

    #[test]
    fn clicking_a_collapsed_heading_finds_its_message() {
        let messages = vec![
            Message::new(MessageKind::User, "You", "Question", None),
            Message::new(MessageKind::Reasoning, "Thinking", "details", None),
        ];
        let area = transcript_inner(Rect::new(0, 3, 40, 6));
        let layout = TranscriptLayout::new(&messages, false, 0, area);

        assert_eq!(layout.message_at_position(0, Position::new(1, 6)), Some(1));
        assert_eq!(layout.message_at_position(0, Position::new(1, 5)), None);
    }

    #[test]
    fn tool_arguments_preview_three_rows_and_output_starts_hidden() {
        let mut messages = [
            Message::new(
                MessageKind::ToolCall,
                "Called shell",
                "{\n  \"command\": \"开始 0123456789 0123456789 FULL_END\"\n}",
                None,
            ),
            Message::new(
                MessageKind::Tool,
                "Completed",
                "output\n0123456789012345678901234567890123456789\nOUTPUT_END",
                None,
            ),
        ];
        let outer = Rect::new(0, 0, 24, 12);
        let area = transcript_inner(outer);
        let mut terminal = Terminal::new(TestBackend::new(outer.width, outer.height)).unwrap();
        let mut scroll = 0;
        let button = Position::new(area.x + 1, area.y);

        let mut draw = |messages: &[Message], scroll| {
            terminal
                .draw(|frame| {
                    let layout = TranscriptLayout::new(messages, false, 0, area);
                    let following_heading = area.y + layout.entries[1].heading.start;
                    assert_eq!(
                        layout.message_at_position(
                            scroll,
                            Position::new(area.x + 1, following_heading)
                        ),
                        Some(1)
                    );
                    layout.draw(frame, scroll);
                })
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .chunks(usize::from(outer.width))
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let preview = draw(&messages, scroll);
        let rows: Vec<_> = preview.lines().collect();
        assert!(rows[0].contains("[+] $ Called shell"));
        assert!(rows[1].contains('{'));
        assert!(rows[2].contains("\"command\":"));
        assert!(!rows[3].trim().is_empty());
        assert!(rows[4].trim().is_empty());
        assert!(rows[5].contains("[+] $ Completed"));
        assert!(rows[6].trim().is_empty());
        assert!(!preview.contains("FULL_END"));
        assert!(!preview.contains("OUTPUT_END"));

        toggle_transcript_message(&mut messages, area, &mut scroll, button);
        let expanded = draw(&messages, scroll);
        assert!(expanded.contains("[-] $ Called shell"));
        assert!(expanded.contains("FULL_END"));

        toggle_transcript_message(&mut messages, area, &mut scroll, button);
        let hidden = draw(&messages, scroll);
        assert!(hidden.contains("[+] $ Called shell"));
        assert!(!hidden.contains("\"command\":"));
        assert!(hidden.lines().nth(2).unwrap().contains("[+] $ Completed"));

        toggle_transcript_message(&mut messages, area, &mut scroll, button);
        assert!(draw(&messages, scroll).contains("FULL_END"));

        toggle_transcript_message(&mut messages, area, &mut scroll, button);
        let output_button = Position::new(button.x, button.y + 2);
        toggle_transcript_message(&mut messages, area, &mut scroll, output_button);
        let expanded = draw(&messages, scroll);
        assert!(expanded.contains("[-] $ Completed"));
        assert!(expanded.contains("OUTPUT_END"));

        toggle_transcript_message(&mut messages, area, &mut scroll, output_button);
        let hidden = draw(&messages, scroll);
        assert!(hidden.contains("[+] $ Completed"));
        assert!(!hidden.contains("output"));
    }

    #[test]
    fn attachment_remove_hit_test_handles_multiple_and_unicode_names() {
        let attachments = vec![
            "/workspace/one.png".to_string(),
            "/workspace/图.png".to_string(),
        ];

        assert_eq!(attachment_remove_index(&attachments, 30), Some(0));
        assert_eq!(attachment_remove_index(&attachments, 42), Some(1));
        assert_eq!(attachment_remove_index(&attachments, 29), None);
    }

    #[test]
    fn compact_layout_renders_without_overlap() {
        let backend = TestBackend::new(60, 16);
        let mut terminal = Terminal::new(backend).unwrap();
        let messages = vec![Message::new(
            MessageKind::Assistant,
            "Assistant",
            "A response that remains visible above the composer.",
            None,
        )];
        let composer = Composer::default();

        terminal
            .draw(|frame| {
                draw_frame(
                    frame,
                    ViewModel {
                        color: false,
                        mode: Mode::Agent,
                        agent_name: "test-agent",
                        user_id: Some("test-user"),
                        model: "test-model",
                        subject: "test-session",
                        turn_metrics: None,
                        cwd: "/workspace",
                        state: RunState::Idle,
                        spinner: 0,
                        messages: &messages,
                        tools: None,
                        composer: &composer,
                        attachments: &["/workspace/report.png".to_string()],
                        scroll_from_bottom: 0,
                        transcript_anchor: None,
                        copy_mode: false,
                    },
                )
            })
            .unwrap();

        let content = terminal.backend().to_string();
        assert!(content.contains("FAE  AGENT:test-agent USER:test-user SESSION:test-session"));
        assert!(content.contains("A response that remains visible"));
        assert!(content.contains("Message"));
        assert!(content.contains("+ Add image"));
        assert!(content.contains("report.png"));
        assert!(content.contains("[x]"));
        assert!(content.contains("Enter send"));
        assert!(content.contains("F2 copy"));
    }

    #[test]
    fn transcript_scrolls_to_last_word_wrapped_line() {
        let backend = TestBackend::new(20, 13);
        let mut terminal = Terminal::new(backend).unwrap();
        let messages = vec![Message::new(
            MessageKind::Assistant,
            "Assistant",
            "1234567890 1234567890 FINAL_END",
            None,
        )];
        let composer = Composer::default();
        let metrics = ExecutionMetrics {
            usage: Some(fae_agent::ExecutionUsage {
                total_tokens: 18_420,
                complete: true,
                ..Default::default()
            }),
            next_context_tokens: Some(6_350),
            max_context_tokens: Some(128_000),
        };

        terminal
            .draw(|frame| {
                draw_frame(
                    frame,
                    ViewModel {
                        color: false,
                        mode: Mode::Agent,
                        agent_name: "agent",
                        user_id: Some("user"),
                        model: "model",
                        subject: "session",
                        turn_metrics: Some(&metrics),
                        cwd: "/workspace",
                        state: RunState::Idle,
                        spinner: 0,
                        messages: &messages,
                        tools: None,
                        composer: &composer,
                        attachments: &[],
                        scroll_from_bottom: 0,
                        transcript_anchor: None,
                        copy_mode: false,
                    },
                )
            })
            .unwrap();

        let content = terminal.backend().to_string();
        for text in ["Turn 18.42k", "Ctx ~6.35k (5.0%)", "FINAL_END", "Message"] {
            assert!(content.contains(text), "{text} missing from {content}");
        }
        let lines: Vec<_> = content.lines().collect();
        let row = |text| lines.iter().position(|line| line.contains(text)).unwrap();
        assert!(row("FINAL_END") < row("Turn 18.42k"));
        assert_eq!(row("Turn 18.42k") + 1, row("Ctx ~6.35k (5.0%)"));
        assert_eq!(row("Ctx ~6.35k (5.0%)") + 1, row("Message"));
    }

    #[test]
    fn plain_transcript_preserves_visible_conversation() {
        let messages = vec![
            Message::new(MessageKind::User, "You", "Question", None),
            Message::new(
                MessageKind::Assistant,
                "Assistant",
                "First line\nSecond line",
                None,
            ),
        ];

        assert_eq!(
            plain_transcript(&messages),
            "> You\n Question\n\n* Assistant\n First line\n Second line"
        );
    }

    #[test]
    fn user_title_points_to_the_agent() {
        let message = Message::new(
            MessageKind::User,
            user_title("test-agent"),
            "Question",
            None,
        );

        assert_eq!(
            plain_transcript(&[message]),
            "> You -> test-agent\n Question"
        );
    }

    #[test]
    fn error_is_expanded_and_preserved_in_plain_transcript() {
        let message = Message::new(
            MessageKind::Error,
            "ERROR",
            "request failed\nconnection reset",
            None,
        );

        assert_eq!(message.visibility, ContentVisibility::Expanded);
        assert!(message.shows_content());
        assert_eq!(
            plain_transcript(&[message]),
            "! ERROR\n request failed\n connection reset"
        );
    }

    #[test]
    fn terminal_event_marks_failed_state() {
        let event = SessionEvent::single_agent(
            1,
            "fae",
            SessionEventData::Failed {
                error: "boom".to_string(),
            },
        );
        assert!(event.is_terminal());
    }
}
