use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Default)]
pub(super) struct Composer {
    pub(super) text: String,
    pub(super) cursor: usize,
    scroll_back: usize,
}

pub(super) struct ComposerLayout<'a> {
    pub(super) lines: Vec<&'a str>,
    pub(super) cursor_column: u16,
    pub(super) cursor_row: usize,
    scroll_back: usize,
}

impl ComposerLayout<'_> {
    pub(super) fn vertical_scroll(&self, visible_height: u16) -> usize {
        self.max_vertical_scroll(visible_height)
            .saturating_sub(self.scroll_back)
    }

    pub(super) fn max_vertical_scroll(&self, visible_height: u16) -> usize {
        self.cursor_row
            .saturating_sub(usize::from(visible_height.saturating_sub(1)))
    }
}

impl Composer {
    pub(super) fn insert(&mut self, value: &str) {
        self.text.insert_str(self.cursor, value);
        self.cursor += value.len();
        self.follow_cursor();
    }
    pub(super) fn backspace(&mut self) {
        if let Some(previous) = self.text[..self.cursor].char_indices().next_back() {
            self.text.drain(previous.0..self.cursor);
            self.cursor = previous.0;
            self.follow_cursor();
        }
    }
    pub(super) fn delete(&mut self) {
        if let Some(next) = self.text[self.cursor..].chars().next() {
            self.text
                .drain(self.cursor..self.cursor.saturating_add(next.len_utf8()));
            self.follow_cursor();
        }
    }
    pub(super) fn move_left(&mut self) {
        if let Some(previous) = self.text[..self.cursor].char_indices().next_back() {
            self.cursor = previous.0;
            self.follow_cursor();
        }
    }
    pub(super) fn move_right(&mut self) {
        if let Some(next) = self.text[self.cursor..].chars().next() {
            self.cursor += next.len_utf8();
            self.follow_cursor();
        }
    }
    pub(super) fn move_home(&mut self) {
        self.cursor = self.text[..self.cursor]
            .rfind('\n')
            .map(|position| position + 1)
            .unwrap_or(0);
        self.follow_cursor();
    }
    pub(super) fn move_end(&mut self) {
        self.cursor = self.text[self.cursor..]
            .find('\n')
            .map(|offset| self.cursor + offset)
            .unwrap_or(self.text.len());
        self.follow_cursor();
    }
    pub(super) fn take(&mut self) -> Option<String> {
        let value = self.text.trim().to_string();
        self.text.clear();
        self.cursor = 0;
        self.follow_cursor();
        (!value.is_empty()).then_some(value)
    }
    pub(super) fn layout(&self, width: u16) -> ComposerLayout<'_> {
        let width = usize::from(width.max(1));
        let mut lines = Vec::new();
        let mut line_start = 0;
        let mut column = 0;
        let mut cursor = None;
        for (start, grapheme) in self.text.grapheme_indices(true) {
            let newline = matches!(grapheme, "\n" | "\r\n");
            // Match the cells that Ratatui can display in this width.
            let cells = grapheme.width();
            let cells = if grapheme.contains(char::is_control) || cells > width {
                0
            } else {
                cells
            };
            if column + cells > width {
                lines.push(&self.text[line_start..start]);
                line_start = start;
                column = 0;
            }
            let end = start + grapheme.len();
            if cursor.is_none() && self.cursor < end {
                let caret_column = if self.cursor == start {
                    column
                } else {
                    column + cells
                };
                cursor = Some((lines.len(), caret_column));
            }
            if newline {
                lines.push(&self.text[line_start..start]);
                line_start = end;
                column = 0;
            } else {
                column += cells;
            }
        }
        let (mut cursor_row, mut cursor_column) = cursor.unwrap_or((lines.len(), column));
        lines.push(&self.text[line_start..]);
        // A caret after the last cell belongs at the start of the next row.
        if cursor_column == width {
            cursor_row += 1;
            cursor_column = 0;
        }
        if cursor_row == lines.len() {
            lines.push("");
        }
        ComposerLayout {
            lines,
            cursor_column: cursor_column as u16,
            cursor_row,
            scroll_back: self.scroll_back,
        }
    }
    pub(super) fn scroll_up(&mut self, lines: u16, max_scroll: usize) {
        self.scroll_back = self
            .scroll_back
            .saturating_add(usize::from(lines))
            .min(max_scroll);
    }
    pub(super) fn scroll_down(&mut self, lines: u16) {
        self.scroll_back = self.scroll_back.saturating_sub(usize::from(lines));
    }
    pub(super) fn follow_cursor(&mut self) {
        self.scroll_back = 0;
    }
}

pub(super) fn parse_steer(input: &str) -> Option<&str> {
    let content = input.strip_prefix("/steer")?;
    if !content.starts_with(char::is_whitespace) {
        return None;
    }
    let content = content.trim();
    (!content.is_empty()).then_some(content)
}
