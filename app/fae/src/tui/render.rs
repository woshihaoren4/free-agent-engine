use super::state::{ContentVisibility, Message, MessageKind};

fn marker(kind: MessageKind) -> &'static str {
    match kind {
        MessageKind::User => ">",
        MessageKind::Assistant => "*",
        MessageKind::ToolCall | MessageKind::Tool => "$",
        MessageKind::Workflow => "+",
        MessageKind::LogError | MessageKind::Error => "!",
        _ => "-",
    }
}
fn heading(message: &Message) -> String {
    let marker = marker(message.kind);
    if message.title.is_empty() {
        marker.into()
    } else {
        format!("{marker} {}", message.title)
    }
}
pub(super) fn message_heading(message: &Message) -> String {
    let disclosure = if message.is_collapsible() {
        if message.visibility == ContentVisibility::Expanded {
            "[-] "
        } else {
            "[+] "
        }
    } else {
        ""
    };
    format!("{disclosure}{}", heading(message))
}
pub(super) fn plain_transcript(messages: &[Message]) -> String {
    messages
        .iter()
        .map(|message| {
            let heading = heading(message);
            if message.content.is_empty() {
                heading
            } else {
                format!(
                    "{heading}\n{}",
                    message
                        .content
                        .lines()
                        .map(|line| format!(" {line}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}
