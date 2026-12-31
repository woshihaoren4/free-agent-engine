use anyhow::Context;
use fae_agent::{
    SessionMessage, SessionMessageRole,
    protocol::{ConversationListRequest, RequestPayload, ResponsePayload},
};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

pub(super) const DEFAULT_LIMIT: usize = 10;
const READ_SIZE: usize = 8192;
const MAX_REMOTE_PAGE: usize = 100;

use super::client::Client;

pub(super) enum History {
    Local(HistoryCursor),
    Remote { before: Option<usize> },
}

impl History {
    pub(super) fn new(remote: bool) -> Self {
        if remote {
            Self::Remote { before: None }
        } else {
            Self::Local(HistoryCursor::default())
        }
    }

    pub(super) fn reset_empty(&mut self) {
        match self {
            Self::Local(cursor) => *cursor = HistoryCursor::at_start(),
            Self::Remote { before } => *before = Some(0),
        }
    }

    pub(super) async fn clear(
        &mut self,
        client: &mut Client,
        path: Option<PathBuf>,
    ) -> anyhow::Result<()> {
        match self {
            Self::Local(cursor) => {
                *cursor =
                    HistoryCursor::at_end(&path.context("Missing local history path")?).await?;
            }
            Self::Remote { before } => *before = Some(remote_end(client).await?),
        }
        Ok(())
    }

    pub(super) async fn load(
        &mut self,
        client: &mut Client,
        path: Option<PathBuf>,
        limit: usize,
    ) -> anyhow::Result<Vec<SessionMessage>> {
        match self {
            Self::Local(cursor) => {
                cursor
                    .load(path.context("Missing local history path")?, limit)
                    .await
            }
            Self::Remote { before } => {
                let mut position = match *before {
                    Some(position) => position,
                    None => remote_end(client).await?,
                };
                let mut messages = Vec::new();
                while position > 0 && messages.len() < limit {
                    let size = position.min(MAX_REMOTE_PAGE).min(limit - messages.len());
                    let page = remote_page(client, position - size, size).await?;
                    position -= size;
                    messages.extend(
                        page.into_iter()
                            .rev()
                            .filter(|m| m.role != SessionMessageRole::Summary),
                    );
                }
                *before = Some(position);
                messages.reverse();
                Ok(messages)
            }
        }
    }
}

async fn remote_page(
    client: &mut Client,
    offset: usize,
    limit: usize,
) -> anyhow::Result<Vec<SessionMessage>> {
    let ResponsePayload::SessionConversationList(page) = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client.request(RequestPayload::SessionConversationList(
            ConversationListRequest {
                offset,
                limit,
                include_sub_agent: false,
            },
        )),
    )
    .await??
    else {
        anyhow::bail!("Expected a conversation page");
    };
    Ok(page.messages)
}

// The API pages from the oldest message. Probe an empty offset, then find the
// first empty offset without transferring the full conversation.
async fn remote_end(client: &mut Client) -> anyhow::Result<usize> {
    let (mut low, mut high) = (0usize, 0usize);
    while !remote_page(client, high, 1).await?.is_empty() {
        low = high + 1;
        high = low.checked_mul(2).context("Remote history is too long")?;
    }
    while low < high {
        let mid = low + (high - low) / 2;
        if remote_page(client, mid, 1).await?.is_empty() {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    Ok(low)
}

#[derive(Default)]
pub(super) struct HistoryCursor {
    before: Option<u64>,
}

impl HistoryCursor {
    pub(super) fn at_start() -> Self {
        Self { before: Some(0) }
    }

    pub(super) async fn at_end(path: &Path) -> io::Result<Self> {
        match tokio::fs::metadata(path).await {
            Ok(metadata) => Ok(Self {
                before: Some(metadata.len()),
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::at_start()),
            Err(error) => Err(error),
        }
    }

    pub(super) async fn load(
        &mut self,
        path: PathBuf,
        limit: usize,
    ) -> anyhow::Result<Vec<SessionMessage>> {
        if self.before == Some(0) {
            return Ok(Vec::new());
        }
        let before = self.before;
        let (messages, next) = tokio::task::spawn_blocking(move || {
            read_before(&path, before, limit)
                .with_context(|| format!("read conversation history `{}`", path.display()))
        })
        .await??;
        self.before = Some(next);
        Ok(messages)
    }
}

// History is append-only until cleared. A byte offset stays stable as new turns are added.
fn read_before(
    path: &Path,
    before: Option<u64>,
    limit: usize,
) -> anyhow::Result<(Vec<SessionMessage>, u64)> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(error) => return Err(error.into()),
    };
    let end = file.metadata()?.len();
    let mut position = before.filter(|&before| before <= end).unwrap_or(end);
    let mut chunk = [0; READ_SIZE];
    let mut line = Vec::new();
    let mut messages = Vec::new();
    while position > 0 {
        let size = position.min(READ_SIZE as u64) as usize;
        position -= size as u64;
        file.seek(SeekFrom::Start(position))?;
        file.read_exact(&mut chunk[..size])?;
        for (index, &byte) in chunk[..size].iter().enumerate().rev() {
            if byte == b'\n' {
                if let Some(message) = decode_line(&mut line)? {
                    messages.push(message);
                    if messages.len() == limit {
                        messages.reverse();
                        // Resume immediately before the separator for the oldest message.
                        return Ok((messages, position + index as u64));
                    }
                }
            } else {
                line.push(byte);
            }
        }
    }
    messages.extend(decode_line(&mut line)?);
    messages.reverse();
    Ok((messages, 0))
}

fn decode_line(line: &mut Vec<u8>) -> serde_json::Result<Option<SessionMessage>> {
    if line.iter().all(u8::is_ascii_whitespace) {
        line.clear();
        return Ok(None);
    }
    line.reverse();
    let message: SessionMessage = serde_json::from_slice(line)?;
    line.clear();
    Ok(matches!(
        message.role,
        SessionMessageRole::User | SessionMessageRole::Assistant
    )
    .then_some(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[tokio::test]
    async fn pages_backward_across_chunks_without_repeating_live_messages() {
        let path = std::env::temp_dir().join(format!("fae-history-{}.jsonl", wd_tools::uuid::v4()));
        let mut file = File::create(&path).unwrap();
        let messages: Vec<_> = (0..115)
            .map(|index| {
                if index == 109 {
                    SessionMessage::assistant("早".repeat(READ_SIZE))
                } else {
                    SessionMessage::user(index.to_string())
                }
            })
            .collect();
        for (index, message) in messages.iter().enumerate() {
            if index == 110 {
                writeln!(
                    file,
                    "\n{}",
                    serde_json::to_string(&SessionMessage::summary("internal")).unwrap()
                )
                .unwrap();
            }
            writeln!(file, "{}", serde_json::to_string(message).unwrap()).unwrap();
        }

        let mut cursor = HistoryCursor::default();
        assert_eq!(
            cursor.load(path.clone(), 10).await.unwrap(),
            messages[105..]
        );
        writeln!(
            file,
            r#"{{"role":"assistant","content":"already shown live"}}"#
        )
        .unwrap();
        assert_eq!(
            cursor.load(path.clone(), 100).await.unwrap(),
            messages[5..105]
        );
        assert_eq!(cursor.load(path.clone(), 10).await.unwrap(), messages[..5]);
        assert!(cursor.load(path.clone(), 10).await.unwrap().is_empty());
        drop(file);
        std::fs::remove_file(path).unwrap();
    }
}
