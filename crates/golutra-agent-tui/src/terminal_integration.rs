//! 终端后端、能力降级和剪贴板等集成；活动区几何与历史滚动由 managed_terminal 统一管理。

use std::{
    fs,
    io::{self, Write},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::InteractiveTerminal;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use crossterm::{
    cursor::MoveTo,
    event::{DisableBracketedPaste, EnableBracketedPaste},
    execute, queue,
    style::{
        Attribute as CrosstermAttribute, Color as CrosstermColor, Colors, Print, SetAttribute,
        SetBackgroundColor, SetColors, SetForegroundColor, SetUnderlineColor,
    },
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::layout::Rect;
use ratatui::{
    backend::{Backend, ClearType, CrosstermBackend, WindowSize},
    buffer::Cell,
    layout::{Position, Size},
    style::{Color, Modifier},
};
use unicode_width::UnicodeWidthStr;

const MAX_OSC52_BYTES: usize = 100 * 1024;
static ALTERNATE_SCREEN_ACTIVE: AtomicBool = AtomicBool::new(true);
static MOUSE_CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);
static ALTERNATE_SCROLL_ACTIVE: AtomicBool = AtomicBool::new(false);

/// 将全屏滚轮转换为方向键，同时保留终端原生文字选择。
pub(crate) struct SetAlternateScroll(pub bool);

impl crossterm::Command for SetAlternateScroll {
    fn write_ansi(&self, writer: &mut impl std::fmt::Write) -> std::fmt::Result {
        writer.write_str(if self.0 { "\x1b[?1007h" } else { "\x1b[?1007l" })
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "alternate scroll requires ANSI",
        ))
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        true
    }
}

pub(crate) fn set_alternate_scroll_active(active: bool) {
    ALTERNATE_SCROLL_ACTIVE.store(active, Ordering::Relaxed);
}

/// Crossterm backend that keeps adjacent wide glyphs contiguous in the output stream.
///
/// Ratatui 0.28 compares the next cell with `previous_x + 1`, even when the previous glyph
/// occupies two columns. The resulting absolute cursor move is visually correct, but terminal
/// scrollback and copied text can materialize the covered column as a space between every CJK
/// glyph. Tracking the displayed end column preserves both the screen and its textual history.
pub(crate) struct ContiguousCrosstermBackend<W: Write> {
    writer: W,
}

impl<W: Write> ContiguousCrosstermBackend<W> {
    pub(crate) const fn new(writer: W) -> Self {
        Self { writer }
    }

    #[cfg(test)]
    fn into_inner(self) -> W {
        self.writer
    }
}

impl<W: Write> Write for ContiguousCrosstermBackend<W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.writer.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

impl<W: Write> Backend for ContiguousCrosstermBackend<W> {
    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut foreground = Color::Reset;
        let mut background = Color::Reset;
        let mut underline = Color::Reset;
        let mut modifier = Modifier::empty();
        let mut previous_end = None;
        let appearance = crate::terminal_appearance::current();

        for (x, y, cell) in content {
            let cell_fg = appearance.color(cell.fg);
            let cell_bg = appearance.color(cell.bg);
            let cell_underline = appearance.color(cell.underline_color);
            // `insert_before` draws the complete temporary buffer, including the reset cell
            // covered by a preceding wide grapheme. That cell is not a terminal character and
            // writing it would erase the grapheme's second column in scrollback.
            if previous_end.is_some_and(|(end, row)| row == y && x < end) {
                continue;
            }
            if !matches!(previous_end, Some((end, row)) if x == end && y == row) {
                queue!(self.writer, MoveTo(x, y))?;
            }
            let width = u16::try_from(UnicodeWidthStr::width(cell.symbol()))
                .unwrap_or(u16::MAX)
                .max(1);
            previous_end = Some((x.saturating_add(width), y));

            if cell.modifier != modifier {
                ModifierDiff {
                    from: modifier,
                    to: cell.modifier,
                }
                .queue(&mut self.writer)?;
                modifier = cell.modifier;
            }
            if cell_fg != foreground || cell_bg != background {
                queue!(
                    self.writer,
                    SetColors(Colors::new(cell_fg.into(), cell_bg.into()))
                )?;
                foreground = cell_fg;
                background = cell_bg;
            }
            if cell_underline != underline {
                queue!(
                    self.writer,
                    SetUnderlineColor(CrosstermColor::from(cell_underline))
                )?;
                underline = cell_underline;
            }
            queue!(self.writer, Print(cell.symbol()))?;
        }

        queue!(
            self.writer,
            SetForegroundColor(CrosstermColor::Reset),
            SetBackgroundColor(CrosstermColor::Reset),
            SetUnderlineColor(CrosstermColor::Reset),
            SetAttribute(CrosstermAttribute::Reset),
        )
    }

    fn append_lines(&mut self, count: u16) -> io::Result<()> {
        CrosstermBackend::new(&mut self.writer).append_lines(count)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        CrosstermBackend::new(&mut self.writer).hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        CrosstermBackend::new(&mut self.writer).show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        // 光标查询会读取终端实际位置，必须先提交缓冲的移动和文字。
        self.writer.flush()?;
        CrosstermBackend::new(&mut self.writer).get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        CrosstermBackend::new(&mut self.writer).set_cursor_position(position)
    }

    fn clear(&mut self) -> io::Result<()> {
        CrosstermBackend::new(&mut self.writer).clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        CrosstermBackend::new(&mut self.writer).clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        let (width, height) = crossterm::terminal::size()?;
        Ok(Size { width, height })
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        let window = crossterm::terminal::window_size()?;
        Ok(WindowSize {
            columns_rows: Size {
                width: window.columns,
                height: window.rows,
            },
            pixels: Size {
                width: window.width,
                height: window.height,
            },
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

struct ModifierDiff {
    from: Modifier,
    to: Modifier,
}

impl ModifierDiff {
    fn queue(self, writer: &mut impl Write) -> io::Result<()> {
        let removed = self.from - self.to;
        if removed.contains(Modifier::REVERSED) {
            queue!(writer, SetAttribute(CrosstermAttribute::NoReverse))?;
        }
        if removed.contains(Modifier::BOLD) {
            queue!(writer, SetAttribute(CrosstermAttribute::NormalIntensity))?;
            if self.to.contains(Modifier::DIM) {
                queue!(writer, SetAttribute(CrosstermAttribute::Dim))?;
            }
        }
        if removed.contains(Modifier::ITALIC) {
            queue!(writer, SetAttribute(CrosstermAttribute::NoItalic))?;
        }
        if removed.contains(Modifier::UNDERLINED) {
            queue!(writer, SetAttribute(CrosstermAttribute::NoUnderline))?;
        }
        if removed.contains(Modifier::DIM) {
            queue!(writer, SetAttribute(CrosstermAttribute::NormalIntensity))?;
        }
        if removed.contains(Modifier::CROSSED_OUT) {
            queue!(writer, SetAttribute(CrosstermAttribute::NotCrossedOut))?;
        }
        if removed.intersects(Modifier::SLOW_BLINK | Modifier::RAPID_BLINK) {
            queue!(writer, SetAttribute(CrosstermAttribute::NoBlink))?;
        }

        let added = self.to - self.from;
        for (modifier, attribute) in [
            (Modifier::REVERSED, CrosstermAttribute::Reverse),
            (Modifier::BOLD, CrosstermAttribute::Bold),
            (Modifier::ITALIC, CrosstermAttribute::Italic),
            (Modifier::UNDERLINED, CrosstermAttribute::Underlined),
            (Modifier::DIM, CrosstermAttribute::Dim),
            (Modifier::CROSSED_OUT, CrosstermAttribute::CrossedOut),
            (Modifier::SLOW_BLINK, CrosstermAttribute::SlowBlink),
            (Modifier::RAPID_BLINK, CrosstermAttribute::RapidBlink),
        ] {
            if added.contains(modifier) {
                queue!(writer, SetAttribute(attribute))?;
            }
        }
        Ok(())
    }
}

/// 启动时终端不回答光标查询则降级；后续布局只使用已知视口，不再发起查询。
pub(crate) struct CursorFallbackBackend<B> {
    inner: B,
    last_known_cursor_position: Position,
    cursor_queries_supported: bool,
}

impl<B> CursorFallbackBackend<B> {
    pub(crate) fn new(inner: B) -> Self {
        Self {
            inner,
            last_known_cursor_position: Position::ORIGIN,
            cursor_queries_supported: true,
        }
    }

    fn resolve_cursor_position(&mut self, result: io::Result<Position>) -> Position {
        match result {
            Ok(position) => self.last_known_cursor_position = position,
            Err(_) => self.cursor_queries_supported = false,
        }
        self.last_known_cursor_position
    }
}

impl<B: Write> Write for CursorFallbackBackend<B> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.inner.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<B: Backend> Backend for CursorFallbackBackend<B> {
    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        self.inner.draw(content)
    }

    fn append_lines(&mut self, count: u16) -> io::Result<()> {
        self.inner.append_lines(count)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        if !self.cursor_queries_supported {
            return Ok(self.last_known_cursor_position);
        }
        let result = self.inner.get_cursor_position();
        Ok(self.resolve_cursor_position(result))
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        let position = position.into();
        self.inner.set_cursor_position(position)?;
        self.last_known_cursor_position = position;
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        self.inner.size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub(crate) fn set_alternate_screen_active(active: bool) {
    ALTERNATE_SCREEN_ACTIVE.store(active, Ordering::Relaxed);
}

pub(crate) fn alternate_screen_active() -> bool {
    ALTERNATE_SCREEN_ACTIVE.load(Ordering::Relaxed)
}

pub(crate) fn set_mouse_capture_active(active: bool) {
    MOUSE_CAPTURE_ACTIVE.store(active, Ordering::Relaxed);
}

pub(crate) fn restored_inline_viewport(saved: Option<Rect>, size: Size) -> Rect {
    let saved = saved.unwrap_or(Rect::new(0, 0, size.width, size.height.max(1)));
    let width = saved.width.min(size.width).max(1);
    let height = saved.height.min(size.height).max(1);
    let max_y = size.height.saturating_sub(height);
    Rect::new(0, saved.y.min(max_y), width, height)
}

/// ANSI cannot selectively replace application-owned scrollback. Purge it
/// before replaying source-backed history; otherwise stale wrapped rows survive above the screen.
pub(crate) fn rebuild_inline_history_terminal(
    terminal: &mut InteractiveTerminal,
) -> io::Result<()> {
    let size = terminal.size()?;
    let height = terminal.current_buffer_mut().area.height;
    terminal
        .backend_mut()
        .write_all(b"\x1b[r\x1b[0m\x1b[H\x1b[2J\x1b[3J\x1b[H")?;
    terminal.restore_inline(Rect::new(
        0,
        0,
        size.width,
        height.max(1).min(size.height.max(1)),
    ))
}

pub(crate) fn copy_to_terminal_clipboard(value: &str) -> io::Result<(usize, bool)> {
    let (value, truncated) = bounded_utf8_prefix(value, MAX_OSC52_BYTES);
    let sequence = osc52_sequence(value);
    let mut stdout = io::stdout();
    stdout.write_all(sequence.as_bytes())?;
    stdout.flush()?;
    Ok((value.len(), truncated))
}

pub(crate) fn edit_prompt_externally(initial: &str) -> io::Result<String> {
    let mut file = tempfile::Builder::new()
        .prefix("golutra-agent-prompt-")
        .suffix(".md")
        .tempfile()?;
    file.write_all(initial.as_bytes())?;
    file.flush()?;

    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| std::env::var("EDITOR").ok())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| if cfg!(windows) { "notepad" } else { "vi" }.to_owned());
    let arguments = shlex::split(&editor)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "editor command is invalid"))?;
    let (program, editor_args) = arguments
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "editor command is empty"))?;

    let status = with_suspended_terminal(|| {
        Command::new(program)
            .args(editor_args)
            .arg(file.path())
            .status()
    })?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "editor exited with status {status}"
        )));
    }
    fs::read_to_string(file.path())
}

pub(crate) fn run_terminal_session(command: Option<&str>) -> io::Result<()> {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| std::env::var("COMSPEC").ok())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| if cfg!(windows) { "cmd.exe" } else { "/bin/sh" }.to_owned());
    let status = with_suspended_terminal(|| {
        let mut process = Command::new(&shell);
        if let Some(command) = command.filter(|command| !command.trim().is_empty()) {
            if cfg!(windows) {
                process.args(["/C", command]);
            } else {
                process.args(["-lc", command]);
            }
        }
        process.status()
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "terminal command exited with status {status}"
        )))
    }
}

fn with_suspended_terminal<T>(operation: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    suspend_terminal()?;
    let result = operation();
    let restored = resume_terminal();
    match (result, restored) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Err(operation_error), Err(restore_error)) => Err(io::Error::other(format!(
            "operation failed: {operation_error}; terminal restore failed: {restore_error}"
        ))),
    }
}

fn suspend_terminal() -> io::Result<()> {
    let alternate_screen = ALTERNATE_SCREEN_ACTIVE.load(Ordering::Relaxed);
    // Windows mouse cleanup restores its saved raw console mode. Disable raw
    // mode last so an external editor receives cooked input during suspension.
    let result = suspend_terminal_output(&mut io::stdout(), alternate_screen)
        .and_then(|()| disable_raw_mode());
    if let Err(error) = result {
        let output_restore = resume_terminal_output(
            &mut io::stdout(),
            alternate_screen,
            MOUSE_CAPTURE_ACTIVE.load(Ordering::Relaxed),
            ALTERNATE_SCROLL_ACTIVE.load(Ordering::Relaxed),
        );
        let raw_restore = enable_raw_mode();
        return Err(combine_terminal_errors(
            "suspend terminal",
            error,
            [
                ("restore terminal output", output_restore),
                ("restore raw mode", raw_restore),
            ],
        ));
    }
    Ok(())
}

fn resume_terminal() -> io::Result<()> {
    let output = resume_terminal_output(
        &mut io::stdout(),
        ALTERNATE_SCREEN_ACTIVE.load(Ordering::Relaxed),
        MOUSE_CAPTURE_ACTIVE.load(Ordering::Relaxed),
        ALTERNATE_SCROLL_ACTIVE.load(Ordering::Relaxed),
    );
    let raw_mode = enable_raw_mode();
    combine_terminal_results([
        ("restore terminal output", output),
        ("restore raw mode", raw_mode),
    ])
}

fn combine_terminal_results<const N: usize>(
    results: [(&'static str, io::Result<()>); N],
) -> io::Result<()> {
    let failures = results
        .into_iter()
        .filter_map(|(label, result)| result.err().map(|error| format!("{label}: {error}")))
        .collect::<Vec<_>>();
    if failures.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(failures.join("; ")))
    }
}

fn combine_terminal_errors<const N: usize>(
    label: &'static str,
    error: io::Error,
    recovery: [(&'static str, io::Result<()>); N],
) -> io::Error {
    let mut failures = vec![format!("{label}: {error}")];
    failures.extend(recovery.into_iter().filter_map(|(label, result)| {
        result
            .err()
            .map(|recovery_error| format!("{label}: {recovery_error}"))
    }));
    io::Error::other(failures.join("; "))
}

fn suspend_terminal_output(writer: &mut impl Write, alternate_screen: bool) -> io::Result<()> {
    execute!(
        writer,
        DisableBracketedPaste,
        SetAlternateScroll(false),
        crossterm::event::DisableMouseCapture
    )?;
    if alternate_screen {
        execute!(writer, LeaveAlternateScreen)?;
    }
    Ok(())
}

fn resume_terminal_output(
    writer: &mut impl Write,
    alternate_screen: bool,
    capture_mouse: bool,
    alternate_scroll: bool,
) -> io::Result<()> {
    if alternate_screen {
        execute!(writer, EnterAlternateScreen)?;
        execute!(writer, SetAlternateScroll(alternate_scroll))?;
    }
    if capture_mouse {
        execute!(writer, crossterm::event::EnableMouseCapture)?;
    }
    execute!(writer, EnableBracketedPaste)
}

fn osc52_sequence(value: &str) -> String {
    format!("\x1b]52;c;{}\x07", STANDARD.encode(value.as_bytes()))
}

fn bounded_utf8_prefix(value: &str, max_bytes: usize) -> (&str, bool) {
    if value.len() <= max_bytes {
        return (value, false);
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    (&value[..end], true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[derive(Default)]
    struct CountingWriter {
        bytes: Vec<u8>,
        writes: usize,
    }

    impl Write for CountingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn buffered_draw_preserves_bytes_and_coalesces_cell_writes() {
        let mut cell = Cell::default();
        cell.set_symbol("字").set_fg(Color::Green);
        let mut direct = ContiguousCrosstermBackend::new(CountingWriter::default());
        let mut buffered =
            ContiguousCrosstermBackend::new(io::BufWriter::new(CountingWriter::default()));
        direct.draw((0..40).map(|i| (i * 2, 0, &cell))).unwrap();
        buffered.draw((0..40).map(|i| (i * 2, 0, &cell))).unwrap();
        Backend::flush(&mut buffered).unwrap();
        let direct = direct.into_inner();
        let buffered = buffered.into_inner().into_inner().ok().unwrap();
        assert_eq!(buffered.bytes, direct.bytes);
        assert_eq!(buffered.writes, 1);
        assert!(direct.writes > 40);
    }

    #[test]
    fn adjacent_cjk_cells_are_written_as_contiguous_text() {
        let mut first = Cell::default();
        first.set_symbol("你");
        let continuation = Cell::default();
        let mut second = Cell::default();
        second.set_symbol("好");
        let second_continuation = Cell::default();
        let mut backend = ContiguousCrosstermBackend::new(Vec::new());

        backend
            .draw(
                [
                    (0, 0, &first),
                    (1, 0, &continuation),
                    (2, 0, &second),
                    (3, 0, &second_continuation),
                ]
                .into_iter(),
            )
            .expect("draw adjacent CJK cells");

        let bytes = backend.into_inner();
        let output = String::from_utf8_lossy(&bytes);
        assert!(output.contains("你好"), "terminal output was {output:?}");
        assert!(
            !output.contains("\x1b[1;2H"),
            "continuation cell was addressed: {output:?}"
        );
        assert!(
            !output.contains("\x1b[1;4H"),
            "continuation cell was addressed: {output:?}"
        );
    }

    #[test]
    fn property_restore_is_bounded_and_idempotent_after_resize() {
        for size in [
            Size::new(1, 1),
            Size::new(40, 8),
            Size::new(80, 24),
            Size::new(200, 80),
        ] {
            for height in [0, 1, 12, 120] {
                for y in [0, 1, 23, 90] {
                    let rect = restored_inline_viewport(Some(Rect::new(0, y, 120, height)), size);
                    assert!(rect.width > 0 && rect.height > 0);
                    assert!(rect.right() <= size.width && rect.bottom() <= size.height);
                    assert_eq!(restored_inline_viewport(Some(rect), size), rect);
                }
            }
        }
    }

    #[test]
    fn restoring_inline_viewport_does_not_append_blank_lines() {
        let mut terminal =
            crate::managed_terminal::Terminal::new(TestBackend::new(80, 24)).unwrap();
        let area = Rect::new(0, 13, 80, 3);
        terminal.restore_inline(area).unwrap();
        assert_eq!(terminal.current_buffer_mut().area, area);
        assert_eq!(
            terminal.backend_mut().get_cursor_position().unwrap(),
            Position::new(0, 13)
        );
    }

    #[test]
    fn osc52_payload_is_base64_encoded() {
        assert_eq!(osc52_sequence("hello"), "\u{1b}]52;c;aGVsbG8=\u{7}");
    }

    #[test]
    fn clipboard_bound_never_splits_utf8() {
        let (prefix, truncated) = bounded_utf8_prefix("ab你cd", 4);
        assert_eq!(prefix, "ab");
        assert!(truncated);
    }

    #[test]
    fn suspended_terminal_preserves_inline_and_alternate_screen_modes() {
        let mut auth_resume = Vec::new();
        resume_terminal_output(&mut auth_resume, true, false, false).expect("auth resume");
        assert!(contains_bytes(&auth_resume, b"\x1b[?1049h"));
        assert!(!contains_bytes(&auth_resume, b"\x1b[?1000h"));
        let mut alternate_suspend = Vec::new();
        suspend_terminal_output(&mut alternate_suspend, true).expect("alternate suspend");
        let mut alternate_resume = Vec::new();
        resume_terminal_output(&mut alternate_resume, true, true, false).expect("alternate resume");
        assert!(contains_bytes(&alternate_suspend, b"\x1b[?1049l"));
        assert!(contains_bytes(&alternate_resume, b"\x1b[?1049h"));

        let mut inline_suspend = Vec::new();
        suspend_terminal_output(&mut inline_suspend, false).expect("inline suspend");
        let mut inline_resume = Vec::new();
        resume_terminal_output(&mut inline_resume, false, false, false).expect("inline resume");
        assert!(!contains_bytes(&inline_suspend, b"\x1b[?1049l"));
        assert!(!contains_bytes(&inline_resume, b"\x1b[?1049h"));

        for output in [alternate_suspend, inline_suspend] {
            assert!(contains_bytes(&output, b"\x1b[?1000l"));
        }
        assert!(contains_bytes(&alternate_resume, b"\x1b[?1000h"));
        assert!(!contains_bytes(&inline_resume, b"\x1b[?1000h"));
    }

    #[test]
    fn history_resume_restores_wheel_translation_without_mouse_capture() {
        let mut output = Vec::new();
        resume_terminal_output(&mut output, true, false, true).expect("history resume");
        assert!(contains_bytes(&output, b"\x1b[?1049h\x1b[?1007h"));
        assert!(!contains_bytes(&output, b"\x1b[?1000h"));
        output.clear();
        suspend_terminal_output(&mut output, true).expect("history suspend");
        assert!(contains_bytes(&output, b"\x1b[?1007l"));
        assert!(contains_bytes(&output, b"\x1b[?1049l"));
        output.clear();
        resume_terminal_output(&mut output, false, false, true).expect("inline resume");
        assert!(!contains_bytes(&output, b"\x1b[?1007h"));
    }

    #[test]
    fn terminal_restore_attempts_report_every_failed_stage() {
        let error = combine_terminal_results([
            ("output", Err(io::Error::other("closed"))),
            ("raw", Err(io::Error::other("unsupported"))),
        ])
        .expect_err("combined failure");

        assert!(error.to_string().contains("output: closed"));
        assert!(error.to_string().contains("raw: unsupported"));
    }

    #[test]
    fn cursor_backend_uses_the_last_known_position_when_queries_fail() {
        let mut backend = CursorFallbackBackend::new(TestBackend::new(80, 24));
        backend
            .set_cursor_position(Position::new(7, 9))
            .expect("set cursor");

        let position = backend.resolve_cursor_position(Err(io::Error::other("no DSR reply")));

        assert_eq!(position, Position::new(7, 9));
        assert!(!backend.cursor_queries_supported);
        assert_eq!(
            backend.get_cursor_position().expect("cached cursor"),
            Position::new(7, 9)
        );
    }

    fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }
}
