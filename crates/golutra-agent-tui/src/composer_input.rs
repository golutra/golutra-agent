use std::{
    cell::{Ref, RefCell},
    ops::Range,
};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// 主聊天输入框的编辑状态。
///
/// 文本仍以 UTF-8 字节索引保存，但所有编辑边界都按 grapheme cluster 计算。
/// 这样组合字符、emoji 和中文输入法提交的字符串不会被拆成无效或半个字符。
#[derive(Debug, Clone, Default)]
pub(crate) struct ComposerInput {
    text: String,
    cursor: usize,
    undo: Vec<ComposerSnapshot>,
    redo: Vec<ComposerSnapshot>,
    pastes: Vec<PastedRange>,
    layout_cache: RefCell<Option<(usize, usize, VisualLayout)>>,
}

impl PartialEq for ComposerInput {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
            && self.cursor == other.cursor
            && self.undo == other.undo
            && self.redo == other.redo
            && self.pastes == other.pastes
    }
}

impl Eq for ComposerInput {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ComposerSnapshot {
    text: String,
    cursor: usize,
    pastes: Vec<PastedRange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PastedRange {
    range: Range<usize>,
    characters: usize,
}

const MAX_UNDO_SNAPSHOTS: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ComposerViewport {
    pub(crate) lines: Vec<String>,
    pub(crate) cursor: (u16, u16),
}

#[derive(Debug, Clone)]
struct VisualLayout {
    text: String,
    lines: Vec<Range<usize>>,
    cursor_line: usize,
    cursor_col: usize,
}

impl ComposerInput {
    pub(crate) fn from_text(text: impl Into<String>) -> Self {
        let mut input = Self::default();
        input.set_text(text);
        input
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn cursor(&self) -> usize {
        self.cursor
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub(crate) fn clear(&mut self) {
        if self.text.is_empty() {
            return;
        }
        self.record_edit();
        self.text.clear();
        self.pastes.clear();
        self.cursor = 0;
    }

    pub(crate) fn reset(&mut self) {
        self.layout_cache.get_mut().take();
        self.text.clear();
        self.pastes.clear();
        self.cursor = 0;
        self.undo.clear();
        self.redo.clear();
    }

    pub(crate) fn set_text(&mut self, text: impl Into<String>) {
        self.layout_cache.get_mut().take();
        self.text = text.into();
        self.pastes.clear();
        self.cursor = self.text.len();
        self.undo.clear();
        self.redo.clear();
    }

    pub(crate) fn trimmed(&self) -> String {
        self.text.trim().to_owned()
    }

    pub(crate) fn insert_char(&mut self, character: char) {
        self.insert_str(character.encode_utf8(&mut [0; 4]));
    }

    pub(crate) fn insert_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.replace_range(self.cursor..self.cursor, text);
    }

    pub(crate) fn insert_paste(&mut self, text: &str) {
        let start = self.cursor;
        self.insert_str(text);
        let characters = text.chars().count();
        if characters > 1000 {
            self.pastes.push(PastedRange {
                range: start..self.cursor,
                characters,
            });
            self.pastes.sort_by_key(|paste| paste.range.start);
        }
    }

    pub(crate) fn delete_backward(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let start = previous_grapheme_boundary(&self.text, self.cursor);
        self.replace_range(start..self.cursor, "");
    }

    pub(crate) fn delete_forward(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        let end = next_grapheme_boundary(&self.text, self.cursor);
        self.replace_range(self.cursor..end, "");
    }

    pub(crate) fn move_left(&mut self) {
        self.cursor = previous_grapheme_boundary(&self.text, self.cursor);
    }

    pub(crate) fn move_right(&mut self) {
        self.cursor = next_grapheme_boundary(&self.text, self.cursor);
    }

    pub(crate) fn move_to_start(&mut self) {
        self.cursor = 0;
    }

    pub(crate) fn move_to_end(&mut self) {
        self.cursor = self.text.len();
    }

    pub(crate) fn move_to_line_start(&mut self) {
        self.cursor = self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index.saturating_add(1));
    }

    pub(crate) fn move_to_line_end(&mut self) {
        self.cursor = self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |offset| self.cursor.saturating_add(offset));
    }

    pub(crate) fn insert_newline(&mut self) {
        self.insert_char('\n');
    }

    pub(crate) fn move_word_left(&mut self) {
        let mut cursor = self.cursor;
        while cursor > 0 {
            let previous = previous_grapheme_boundary(&self.text, cursor);
            if !self.text[previous..cursor].chars().all(char::is_whitespace) {
                break;
            }
            cursor = previous;
        }
        while cursor > 0 {
            let previous = previous_grapheme_boundary(&self.text, cursor);
            if self.text[previous..cursor]
                .chars()
                .all(|character| !character.is_alphanumeric() && character != '_')
            {
                break;
            }
            cursor = previous;
        }
        self.cursor = cursor;
    }

    pub(crate) fn move_word_right(&mut self) {
        let mut cursor = self.cursor;
        while cursor < self.text.len() {
            let next = next_grapheme_boundary(&self.text, cursor);
            if !self.text[cursor..next].chars().all(char::is_whitespace) {
                break;
            }
            cursor = next;
        }
        while cursor < self.text.len() {
            let next = next_grapheme_boundary(&self.text, cursor);
            if self.text[cursor..next]
                .chars()
                .all(|character| !character.is_alphanumeric() && character != '_')
            {
                break;
            }
            cursor = next;
        }
        self.cursor = cursor;
    }

    pub(crate) fn delete_word_backward(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let end = self.cursor;
        self.move_word_left();
        let start = self.cursor;
        self.cursor = end;
        if start < end {
            self.replace_range(start..end, "");
        }
    }

    pub(crate) fn delete_word_forward(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        let start = self.cursor;
        self.move_word_right();
        let end = self.cursor;
        self.cursor = start;
        if start < end {
            self.replace_range(start..end, "");
        }
    }

    pub(crate) fn delete_to_line_end(&mut self) {
        let end = self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |offset| self.cursor + offset);
        if end > self.cursor {
            self.replace_range(self.cursor..end, "");
        }
    }

    pub(crate) fn delete_current_line(&mut self) {
        if self.text.is_empty() {
            return;
        }
        let mut start = self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index.saturating_add(1));
        let end = self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |offset| {
                self.cursor.saturating_add(offset).saturating_add(1)
            });
        if end == self.text.len() && start > 0 {
            start = start.saturating_sub(1);
        }
        if start == end {
            return;
        }
        self.replace_range(start..end, "");
    }

    pub(crate) fn insert_line_below(&mut self) {
        self.move_to_line_end();
        self.insert_newline();
    }

    pub(crate) fn insert_line_above(&mut self) {
        self.move_to_line_start();
        self.insert_newline();
    }

    pub(crate) fn move_line_up(&mut self) -> bool {
        let line_start = self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        if line_start == 0 {
            return false;
        }
        let previous_end = line_start - 1;
        let previous_start = self.text[..previous_end]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        let column = self.text[line_start..self.cursor].graphemes(true).count();
        self.cursor = grapheme_offset(&self.text[previous_start..previous_end], column)
            .saturating_add(previous_start);
        true
    }

    pub(crate) fn move_line_down(&mut self) -> bool {
        let line_start = self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        let Some(next_start) = self.text[self.cursor..]
            .find('\n')
            .map(|offset| self.cursor + offset + 1)
        else {
            return false;
        };
        let next_end = self.text[next_start..]
            .find('\n')
            .map_or(self.text.len(), |offset| next_start + offset);
        let column = self.text[line_start..self.cursor].graphemes(true).count();
        self.cursor =
            grapheme_offset(&self.text[next_start..next_end], column).saturating_add(next_start);
        true
    }

    pub(crate) fn replace_range(&mut self, range: Range<usize>, value: &str) {
        if range.start > range.end
            || range.end > self.text.len()
            || !self.text.is_char_boundary(range.start)
            || !self.text.is_char_boundary(range.end)
        {
            return;
        }
        self.record_edit();
        self.pastes.retain_mut(|paste| {
            let paste = &mut paste.range;
            if paste.end <= range.start {
                return true;
            }
            if paste.start >= range.end {
                paste.start = paste.start - range.len() + value.len();
                paste.end = paste.end - range.len() + value.len();
                return true;
            }
            false
        });
        self.text.replace_range(range.clone(), value);
        self.cursor = range.start.saturating_add(value.len());
    }

    pub(crate) fn undo(&mut self) -> bool {
        let Some(snapshot) = self.undo.pop() else {
            return false;
        };
        self.redo.push(self.snapshot());
        self.restore(snapshot);
        true
    }

    pub(crate) fn redo(&mut self) -> bool {
        let Some(snapshot) = self.redo.pop() else {
            return false;
        };
        self.undo.push(self.snapshot());
        self.restore(snapshot);
        true
    }

    fn record_edit(&mut self) {
        self.layout_cache.get_mut().take();
        let snapshot = self.snapshot();
        if self.undo.last() != Some(&snapshot) {
            self.undo.push(snapshot);
            if self.undo.len() > MAX_UNDO_SNAPSHOTS {
                self.undo.remove(0);
            }
        }
        self.redo.clear();
    }

    fn snapshot(&self) -> ComposerSnapshot {
        ComposerSnapshot {
            text: self.text.clone(),
            cursor: self.cursor,
            pastes: self.pastes.clone(),
        }
    }

    fn restore(&mut self, snapshot: ComposerSnapshot) {
        self.layout_cache.get_mut().take();
        self.text = snapshot.text;
        self.cursor = snapshot.cursor.min(self.text.len());
        self.pastes = snapshot.pastes;
    }

    /// 根据终端可用列数计算可见行和真实光标位置。
    ///
    /// 输入框最多显示 `max_rows` 行；内容超过高度时，视口跟随光标，保证输入法候选
    /// 窗口始终锚定在当前插入点附近，而不是停留在已经滚出屏幕的旧位置。
    pub(crate) fn viewport(&self, width: u16, max_rows: u16) -> ComposerViewport {
        let width = usize::from(width.max(1));
        let max_rows = usize::from(max_rows.max(1));
        let layout = self.visual_layout(width);
        let cursor_line = layout.cursor_line.min(layout.lines.len().saturating_sub(1));
        let start = cursor_line.saturating_sub(max_rows.saturating_sub(1));
        let end = (start + max_rows).min(layout.lines.len());
        let lines = layout.lines[start..end]
            .iter()
            .map(|range| layout.text[range.clone()].to_owned())
            .collect();
        let cursor = (
            layout.cursor_col.min(u16::MAX as usize) as u16,
            cursor_line.saturating_sub(start).min(u16::MAX as usize) as u16,
        );
        ComposerViewport { lines, cursor }
    }

    fn visual_layout(&self, width: usize) -> Ref<'_, VisualLayout> {
        let hit = self
            .layout_cache
            .borrow()
            .as_ref()
            .is_some_and(|(cached_width, cursor, _)| {
                *cached_width == width && *cursor == self.cursor
            });
        if !hit {
            *self.layout_cache.borrow_mut() =
                Some((width, self.cursor, self.compute_visual_layout(width)));
        }
        Ref::map(self.layout_cache.borrow(), |cache| {
            &cache.as_ref().expect("composer layout").2
        })
    }

    fn compute_visual_layout(&self, width: usize) -> VisualLayout {
        let mut text = String::new();
        let mut offset = 0;
        let mut cursor = self.cursor;
        for paste in &self.pastes {
            let characters = paste.characters;
            let paste = &paste.range;
            if self.cursor > paste.start && self.cursor < paste.end {
                continue;
            }
            text.push_str(&self.text[offset..paste.start]);
            let label = format!("[Pasted Content {characters} chars]");
            if self.cursor >= paste.end {
                cursor = cursor - paste.len() + label.len();
            }
            text.push_str(&label);
            offset = paste.end;
        }
        text.push_str(&self.text[offset..]);
        let mut lines = Vec::new();
        let mut line_start = 0;
        let mut line_width = 0;
        let mut cursor_line = 0;
        let mut cursor_col = 0;
        let mut cursor_recorded = cursor == 0;

        for (start, grapheme) in text.grapheme_indices(true) {
            if grapheme == "\n" {
                if !cursor_recorded && cursor == start {
                    cursor_line = lines.len();
                    cursor_col = line_width;
                    cursor_recorded = true;
                }
                lines.push(line_start..start);
                line_start = start + grapheme.len();
                line_width = 0;
                if cursor == line_start {
                    cursor_line = lines.len();
                    cursor_col = 0;
                    cursor_recorded = true;
                }
                continue;
            }

            let grapheme_width = UnicodeWidthStr::width(grapheme);
            if line_width > 0 && line_width + grapheme_width > width {
                lines.push(line_start..start);
                line_start = start;
                line_width = 0;
                if cursor == start {
                    cursor_line = lines.len();
                    cursor_col = 0;
                    cursor_recorded = true;
                }
            }

            if !cursor_recorded && cursor == start {
                cursor_line = lines.len();
                cursor_col = line_width;
                cursor_recorded = true;
            }

            line_width += grapheme_width;
            let end = start + grapheme.len();
            if line_width >= width {
                lines.push(line_start..end);
                line_start = end;
                line_width = 0;
                if cursor == end {
                    cursor_line = lines.len();
                    cursor_col = 0;
                    cursor_recorded = true;
                }
            } else if cursor == end {
                cursor_line = lines.len();
                cursor_col = line_width;
                cursor_recorded = true;
            }
        }

        if line_start <= text.len() {
            lines.push(line_start..text.len());
        }
        if lines.is_empty() {
            lines.push(0..0);
        }
        if !cursor_recorded {
            cursor_line = lines.len().saturating_sub(1);
            cursor_col = line_width;
        }

        VisualLayout {
            text,
            lines,
            cursor_line,
            cursor_col,
        }
    }
}

fn previous_grapheme_boundary(text: &str, cursor: usize) -> usize {
    text[..cursor]
        .grapheme_indices(true)
        .next_back()
        .map_or(0, |(start, _)| start)
}

pub(crate) fn delete_last_grapheme(text: &mut String) {
    let end = text.len();
    if end == 0 {
        return;
    }
    let start = previous_grapheme_boundary(text, end);
    text.replace_range(start..end, "");
}

fn next_grapheme_boundary(text: &str, cursor: usize) -> usize {
    text[cursor..]
        .graphemes(true)
        .next()
        .map_or(text.len(), |grapheme| cursor + grapheme.len())
}

fn grapheme_offset(text: &str, count: usize) -> usize {
    text.grapheme_indices(true)
        .nth(count)
        .map_or(text.len(), |(offset, _)| offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_paste_folding_preserves_submission_edits_and_undo() {
        let pasted = "你好👩‍💻\n".repeat(300);
        let mut input = ComposerInput::from_text("before ");
        input.insert_paste(&pasted);
        assert_eq!(input.text(), format!("before {pasted}"));
        assert!(
            input
                .viewport(80, 3)
                .lines
                .join("\n")
                .contains("[Pasted Content")
        );
        input.insert_str(" after");
        input.move_to_start();
        input.insert_str("prefix ");
        assert!(
            input
                .viewport(80, 3)
                .lines
                .join("\n")
                .contains("[Pasted Content")
        );
        assert_eq!(input.text(), format!("prefix before {pasted} after"));
        assert!(input.undo());
        assert_eq!(input.text(), format!("before {pasted} after"));
        assert!(input.redo());
        input.move_to_end();
        for _ in 0..7 {
            input.move_left();
        }
        assert!(
            !input
                .viewport(80, 3)
                .lines
                .join("\n")
                .contains("[Pasted Content")
        );
        input.delete_backward();
        assert!(input.pastes.is_empty());
        assert!(input.undo());
        input.move_to_end();
        assert!(
            input
                .viewport(80, 3)
                .lines
                .join("\n")
                .contains("[Pasted Content")
        );
    }

    #[test]
    fn adjacent_pastes_fold_independently() {
        let mut input = ComposerInput::default();
        input.insert_paste(&"a".repeat(1001));
        input.insert_paste(&"中".repeat(1002));
        assert_eq!(
            input.viewport(100, 3).lines[0],
            "[Pasted Content 1001 chars][Pasted Content 1002 chars]"
        );
        assert!(input.undo());
        assert_eq!(input.text(), "a".repeat(1001));
        assert!(input.redo());
        assert_eq!(input.pastes.len(), 2);
    }

    #[test]
    fn cached_viewport_tracks_edits_cursor_undo_reset_and_width() {
        let mut input = ComposerInput::from_text("你好👨‍👩‍👧‍👦 e\u{301}\nsecond");
        for step in 0..12 {
            for width in [4, 12, 4] {
                let mut uncached = input.clone();
                uncached.layout_cache.get_mut().take();
                assert_eq!(input.viewport(width, 3), uncached.viewport(width, 3));
                assert_eq!(input, uncached);
            }
            match step {
                0 => input.move_left(),
                1 => input.insert_str("中"),
                2 => input.delete_backward(),
                3 => {
                    input.undo();
                }
                4 => {
                    input.redo();
                }
                5 => input.move_to_start(),
                6 => input.delete_forward(),
                7 => input.replace_range(0..0, "prefix"),
                8 => input.clear(),
                9 => input.set_text("new\ntext"),
                10 => input.reset(),
                _ => input.insert_char('新'),
            }
        }
    }

    #[test]
    fn property_grapheme_edit_undo_and_redo_round_trip() {
        for prefix in ["", "中文", "a\n", "👨‍👩‍👧"] {
            for unit in ["a", "中", "👍🏽", "🇨🇳", "e\u{301}", "👩‍💻"] {
                let mut input = ComposerInput::from_text(prefix);
                input.insert_str(unit);
                let original = input.snapshot();
                input.delete_backward();
                assert_eq!(input.text(), prefix);
                assert!(input.undo());
                assert_eq!(input.snapshot(), original);
                assert!(input.redo());
                assert_eq!(input.text(), prefix);
                assert_eq!(input.cursor(), prefix.len());
            }
        }
    }

    #[test]
    fn edits_graphemes_without_splitting_emoji_or_combining_marks() {
        let mut input = ComposerInput::default();
        input.insert_str("a👍e\u{301}中");
        input.move_left();
        input.delete_backward();
        assert_eq!(input.text(), "a👍中");
        input.move_to_start();
        input.move_right();
        input.delete_forward();
        assert_eq!(input.text(), "a中");
    }

    #[test]
    fn chinese_display_width_drives_cursor_column() {
        let mut input = ComposerInput::default();
        input.insert_str("你好a");
        let viewport = input.viewport(20, 3);
        assert_eq!(viewport.lines, vec!["你好a"]);
        assert_eq!(viewport.cursor, (5, 0));
    }

    #[test]
    fn long_input_keeps_cursor_visible_in_a_small_viewport() {
        let mut input = ComposerInput::default();
        input.insert_str("一二三四五六七八");
        let viewport = input.viewport(4, 2);
        assert_eq!(viewport.lines, vec!["七八", ""]);
        assert_eq!(viewport.cursor, (0, 1));
    }

    #[test]
    fn cursor_before_wrapped_grapheme_stays_on_the_new_visual_line() {
        let mut input = ComposerInput::default();
        input.insert_str("abc中");
        input.move_left();

        assert_eq!(input.viewport(4, 3).cursor, (0, 1));
    }

    #[test]
    fn pasted_newlines_create_editable_visual_lines() {
        let mut input = ComposerInput::default();
        input.insert_str("第一行\n第二行");
        input.move_left();
        input.move_left();
        assert_eq!(input.viewport(20, 3).cursor, (2, 1));
        input.delete_backward();
        assert_eq!(input.text(), "第一行\n二行");
    }

    #[test]
    fn undo_redo_and_word_edits_preserve_unicode_boundaries() {
        let mut input = ComposerInput::default();
        input.insert_str("hello 世界");
        input.delete_word_backward();
        assert_eq!(input.text(), "hello ");
        assert!(input.undo());
        assert_eq!(input.text(), "hello 世界");
        assert!(input.redo());
        assert_eq!(input.text(), "hello ");
    }

    #[test]
    fn multiline_vertical_motion_uses_grapheme_columns() {
        let mut input = ComposerInput::default();
        input.set_text("abcd\n你👍x\nlast");
        input.move_to_start();
        for _ in 0..3 {
            input.move_right();
        }
        assert!(input.move_line_down());
        assert_eq!(&input.text()[..input.cursor()], "abcd\n你👍x");
        assert!(input.move_line_down());
        assert_eq!(&input.text()[..input.cursor()], "abcd\n你👍x\nlas");
        assert!(input.move_line_up());
        assert_eq!(&input.text()[..input.cursor()], "abcd\n你👍x");
    }
}
