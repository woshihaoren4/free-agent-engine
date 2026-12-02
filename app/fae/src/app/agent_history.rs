use anyhow::Context;
use fae_agent::{SessionMessage, SessionMessageRole};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

pub(super) const DEFAULT_LIMIT: usize = 10;
const READ_SIZE: usize = 8192;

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
    Ok((message.role != SessionMessageRole::Summary).then_some(message))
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
