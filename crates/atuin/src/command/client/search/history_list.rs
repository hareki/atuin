use std::time::Duration;

use atuin_client::history::History;
use atuin_client::settings::{UiColumn, UiColumnType};
use atuin_client::theme::{Meaning, Theme};
use atuin_common::string::align::Alignment;
use atuin_common::string::ellipsis::{Indicator, Pos};
use atuin_common::string::{EllipsizeExt as _, EscapeNonPrintablePosixExt as _, Measure};
use atuin_common::time::{DateTimeExt, DurationExt, TimestampExt};
use easy_cast::Conv;
use itertools::Itertools;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use ratatui::backend::FromCrossterm;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::{Block, StatefulWidget, Widget};

use super::engines::{AnySearchEngine, SearchEngine};
use super::selection_ext::get_selection_style;
use super::syntax;

pub struct HistoryHighlighter<'a> {
    pub engine: &'a AnySearchEngine,
    pub search_input: &'a str,
}

impl HistoryHighlighter<'_> {
    pub fn get_highlight_indices(&self, command: &str) -> Vec<usize> {
        self.engine.get_highlight_indices(command, self.search_input)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EmptyHistoryRow {
    Hidden,
    Prompt,
}

#[allow(clippy::struct_excessive_bools)]
pub struct HistoryList<'a> {
    history: &'a [History],
    block: Option<Block<'a>>,
    inverted: bool,
    now: &'a dyn Fn() -> Timestamp,
    /// Time zone absolute timestamps are rendered in
    tz: &'a TimeZone,
    theme: &'a Theme,
    history_highlighter: HistoryHighlighter<'a>,
    syntax_highlight: bool,
    empty_history_row: EmptyHistoryRow,
    /// Columns to display (in order, after the left padding)
    columns: &'a [UiColumn],
}

#[derive(Default)]
pub struct ListState {
    offset: usize,
    selected: usize,
    max_entries: usize,
}

impl ListState {
    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn max_entries(&self) -> usize {
        self.max_entries
    }

    pub fn offset(&self) -> usize {
        self.offset
    }

    pub fn select(&mut self, index: usize) {
        self.selected = index;
    }
}

impl StatefulWidget for HistoryList<'_> {
    type State = ListState;

    fn render(mut self, area: Rect, buf: &mut Buffer, state: &mut Self::State) {
        let list_area = self.block.take().map_or(area, |b| {
            let inner_area = b.inner(area);
            b.render(area, buf);
            inner_area
        });

        if list_area.width < 1 || list_area.height < 1 {
            return;
        }

        if self.history.is_empty() {
            state.offset = 0;
            state.max_entries = 0;

            // Ultracompact mode renders the prompt as part of the selected
            // history row. Preserve that prompt when the current filter has no
            // matches so the UI does not appear blank.
            if self.empty_history_row == EmptyHistoryRow::Prompt {
                DrawState {
                    buf,
                    list_area,
                    x: 0,
                    y: 0,
                    state,
                    inverted: self.inverted,
                    now: &self.now,
                    tz: self.tz,
                    theme: self.theme,
                    history_highlighter: self.history_highlighter,
                    syntax_highlight: self.syntax_highlight,
                    columns: self.columns,
                }
                .render_empty_row();
            }

            return;
        }

        let list_height = usize::conv(list_area.height);

        let (start, end) = self.get_items_bounds(state.selected, state.offset, list_height);
        state.offset = start;
        state.max_entries = end - start;

        let mut s = DrawState {
            buf,
            list_area,
            x: 0,
            y: 0,
            state,
            inverted: self.inverted,
            now: &self.now,
            tz: self.tz,
            theme: self.theme,
            history_highlighter: self.history_highlighter,
            syntax_highlight: self.syntax_highlight,
            columns: self.columns,
        };

        for item in self.history.iter().skip(state.offset).take(end - start) {
            s.render_row(item);

            // reset line
            s.y += 1;
            s.x = 0;
        }
    }
}

impl<'a> HistoryList<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        history: &'a [History],
        inverted: bool,
        now: &'a dyn Fn() -> Timestamp,
        tz: &'a TimeZone,
        theme: &'a Theme,
        history_highlighter: HistoryHighlighter<'a>,
        syntax_highlight: bool,
        columns: &'a [UiColumn],
    ) -> Self {
        Self {
            history,
            block: None,
            inverted,
            now,
            tz,
            theme,
            history_highlighter,
            syntax_highlight,
            empty_history_row: EmptyHistoryRow::Hidden,
            columns,
        }
    }

    pub fn block(mut self, block: Block<'a>) -> Self {
        self.block = Some(block);
        self
    }

    pub fn ultracompact(mut self, ultracompact: bool) -> Self {
        self.empty_history_row = if ultracompact {
            EmptyHistoryRow::Prompt
        } else {
            EmptyHistoryRow::Hidden
        };
        self
    }

    fn get_items_bounds(&self, selected: usize, offset: usize, height: usize) -> (usize, usize) {
        let offset = offset.min(self.history.len().saturating_sub(1));

        // let max_scroll_space = height.min(10).min(self.history.len() - selected);
        let scroll_margin = height / 2;
        let max_scroll_space =
            height.saturating_sub(scroll_margin).min(self.history.len() - selected);
        if offset + height < selected + max_scroll_space {
            let end = selected + max_scroll_space;
            (end - height, end)
        } else if selected < offset {
            (selected, selected + height)
        } else {
            (offset, offset + height)
        }
    }
}

/// Cell widths of one result row: the left padding, then each configured column.
#[derive(Clone, Copy)]
pub struct RowLayout<'a> {
    columns: &'a [UiColumn],
    width: u16,
}

impl<'a> RowLayout<'a> {
    /// Width of the blank padding that starts every row.
    const LEFT_PADDING_WIDTH: u16 = 1;

    pub fn new(columns: &'a [UiColumn], width: u16) -> Self {
        Self { columns, width }
    }

    /// Width every expanding column gets once the left padding and the fixed columns are placed.
    fn expand_width(self) -> u16 {
        let fixed = self
            .columns
            .iter()
            .filter(|c| !c.expand)
            .map(|c| c.width.saturating_add(1))
            .fold(0, u16::saturating_add);
        self.width.saturating_sub(Self::LEFT_PADDING_WIDTH.saturating_add(fixed))
    }

    fn column_width(self, column: &UiColumn) -> u16 {
        if column.expand {
            self.expand_width()
        } else {
            column.width
        }
    }

    /// Cells the command text gets before it is ellipsized, or `None` without a command column.
    ///
    /// The command runs to the end of the row whether or not its column expands.
    pub fn command_width(self) -> Option<u16> {
        let command = self.columns.iter().position(|c| c.column_type == UiColumnType::Command)?;
        let start = self.columns[..command]
            .iter()
            .map(|c| self.column_width(c).saturating_add(1))
            .fold(Self::LEFT_PADDING_WIDTH, u16::saturating_add);
        Some(self.width.saturating_sub(start))
    }
}

#[allow(clippy::struct_excessive_bools)]
struct DrawState<'a> {
    buf: &'a mut Buffer,
    list_area: Rect,
    x: u16,
    y: u16,
    state: &'a ListState,
    inverted: bool,
    now: &'a dyn Fn() -> Timestamp,
    /// Time zone absolute timestamps are rendered in
    tz: &'a TimeZone,
    theme: &'a Theme,
    history_highlighter: HistoryHighlighter<'a>,
    syntax_highlight: bool,
    columns: &'a [UiColumn],
}

impl DrawState<'_> {
    /// Check if current row is selected
    fn is_selected(&self) -> bool {
        self.y as usize + self.state.offset == self.state.selected()
    }

    fn render_empty_row(&mut self) {
        self.left_padding();
        self.draw(
            self.history_highlighter.search_input,
            Style::from_crossterm(self.theme.as_style(Meaning::Base)),
        );
        self.fill_row_remainder();
    }

    /// Render a complete row for a history item based on configured columns.
    fn render_row(&mut self, h: &History) {
        // Draw left padding (1 space)
        self.left_padding();

        let layout = RowLayout::new(self.columns, self.list_area.width);

        let style = self.theme.as_style(Meaning::Base);
        // Render each configured column
        for (idx, column) in self.columns.iter().enumerate() {
            if idx != 0 {
                self.draw(" ", Style::from_crossterm(style));
            }
            let width = layout.column_width(column);
            match column.column_type {
                UiColumnType::Duration => self.duration(h, width),
                UiColumnType::Time => self.time(h, width),
                UiColumnType::Datetime => self.datetime(h, width),
                UiColumnType::Directory => self.directory(h, width),
                UiColumnType::Host => self.host(h, width),
                UiColumnType::User => self.user(h, width),
                UiColumnType::Exit => self.exit_code(h, width),
                UiColumnType::Command => self.command(h, width),
            }
        }

        // Fill remaining row width with selection background if selected
        self.fill_row_remainder();
    }

    /// Draw 1 space left padding
    fn left_padding(&mut self) {
        self.draw(" ", Style::default());
    }

    /// Fill remaining row width with selection background (for selected rows)
    fn fill_row_remainder(&mut self) {
        if !self.is_selected() {
            return;
        }

        let selection_style = get_selection_style(self.theme);
        let remaining = self.list_area.width.saturating_sub(self.x);
        if remaining > 0 {
            let spaces = " ".repeat(remaining as usize);
            self.draw(&spaces, selection_style);
        }
    }

    fn duration(&mut self, h: &History, width: u16) {
        let style = self.theme.as_style(if h.success() {
            Meaning::AlertInfo
        } else {
            Meaning::AlertError
        });
        let duration = Duration::saturating_from_nanos_i64(h.duration);
        let formatted = duration.display().largest_unit().to_string();
        let w = usize::conv(width);
        // Right-align within the column, ellipsizing if it somehow overflows.
        let display = formatted.pad_ellipsize(
            Measure::Columns(w),
            Pos::End,
            Indicator::UNICODE,
            Alignment::End,
        );
        self.draw(&display, Style::from_crossterm(style));
    }

    fn time(&mut self, h: &History, width: u16) {
        let style = self.theme.as_style(Meaning::Guidance);

        let time = (self.now)().saturating_duration_since(h.timestamp).display().largest_unit();

        // Format as "Xs ago" right-aligned within column width
        let w = usize::conv(width);
        let time_str = format!("{time} ago");

        let display = time_str.pad_ellipsize(
            Measure::Columns(w),
            Pos::End,
            Indicator::UNICODE,
            Alignment::End,
        );
        self.draw(&display, Style::from_crossterm(style));
    }

    fn command(&mut self, h: &History, _width: u16) {
        let style = self.theme.as_style(Meaning::Base);

        // Build the normalized command string (whitespace-collapsed, control chars escaped)
        let normalized: String =
            h.command.escape_non_printable().split_ascii_whitespace().join(" ");

        let highlight_indices = self.history_highlighter.get_highlight_indices(&normalized);

        let syntax = if self.syntax_highlight {
            syntax::classify(&normalized, h.shell.as_deref())
        } else {
            Vec::new()
        };

        // Calculate the available width for the command text.
        // `self.x` is already past the left padding and any preceding columns,
        // so the remaining width is how far we can draw.
        let avail = usize::conv(self.list_area.width.saturating_sub(self.x));

        // Truncate long commands from the middle to show both start and end,
        // so users can identify commands even in narrow terminals (issue #3596).
        let ellipsized =
            normalized.ellipsize(Measure::Columns(avail), Pos::Middle, Indicator::UNICODE);
        let display = ellipsized.to_string();
        for (i, ch) in display.char_indices() {
            if self.x > self.list_area.width {
                return;
            }
            // Map each output cell back to its source byte and test the existing
            // highlight set; a cell on the spliced ellipsis maps to None and is
            // never highlighted (this is why the "…" never gets the highlight style).
            let source_byte = ellipsized.source_index(i);
            let highlighted = source_byte.is_some_and(|b| highlight_indices.contains(&b));
            // Search matches take precedence and use the dedicated Highlight
            // color; otherwise fall back to this byte's syntax color, or Base.
            let char_style = if highlighted {
                self.theme.as_style(Meaning::Highlight)
            } else {
                source_byte
                    .and_then(|b| syntax.get(b))
                    .map_or(style, |&meaning| self.theme.as_style(meaning))
            };

            let mut ch_buf = [0u8; 4];
            self.draw(ch.encode_utf8(&mut ch_buf), Style::from_crossterm(char_style));
        }
    }

    /// Render the absolute datetime column (e.g., "2025-01-22 14:35")
    fn datetime(&mut self, h: &History, width: u16) {
        let style = self.theme.as_style(Meaning::Annotation);
        let formatted = self.tz.to_datetime(h.timestamp).display().ymd_hm().to_string();
        let w = usize::conv(width);
        let display = formatted.pad_ellipsize(
            Measure::Columns(w),
            Pos::End,
            Indicator::UNICODE,
            Alignment::Start,
        );
        self.draw(&display, Style::from_crossterm(style));
    }

    /// Render the directory column (working directory, truncated)
    fn directory(&mut self, h: &History, width: u16) {
        let style = self.theme.as_style(Meaning::Annotation);
        let w = usize::conv(width);
        let cwd = &h.cwd;
        // Elide from the left with "…" so the leaf directory stays visible;
        // pad to the column width when it already fits.
        let display = cwd.pad_ellipsize(
            Measure::Columns(w),
            Pos::Start,
            Indicator::UNICODE,
            Alignment::Start,
        );
        self.draw(&display, Style::from_crossterm(style));
    }

    /// Render the host column (just the hostname)
    fn host(&mut self, h: &History, width: u16) {
        let style = self.theme.as_style(Meaning::Annotation);
        let w = usize::conv(width);
        // Database stores hostname as "hostname:username"
        let host = h.cmd_origin.host().into_inner();
        let display =
            host.pad_ellipsize(Measure::Columns(w), Pos::End, Indicator::UNICODE, Alignment::Start);
        self.draw(&display, Style::from_crossterm(style));
    }

    /// Render the user column
    fn user(&mut self, h: &History, width: u16) {
        let style = self.theme.as_style(Meaning::Annotation);
        let w = usize::conv(width);
        // Database stores hostname as "hostname:username"
        let user = h.cmd_origin.user().into_inner();
        let display =
            user.pad_ellipsize(Measure::Columns(w), Pos::End, Indicator::UNICODE, Alignment::Start);
        self.draw(&display, Style::from_crossterm(style));
    }

    /// Render the exit code column
    fn exit_code(&mut self, h: &History, width: u16) {
        let style = if h.success() {
            self.theme.as_style(Meaning::AlertInfo)
        } else {
            self.theme.as_style(Meaning::AlertError)
        };
        let w = usize::conv(width);
        let display = format!("{:>w$}", h.exit);
        self.draw(&display, Style::from_crossterm(style));
    }

    fn draw(&mut self, s: &str, mut style: Style) {
        let cx = self.list_area.left() + self.x;

        let cy = if self.inverted {
            self.list_area.top() + self.y
        } else {
            self.list_area.bottom() - self.y - 1
        };

        // Apply selection background color to selected row
        if self.is_selected() {
            let selection_style = get_selection_style(self.theme);
            if let Some(bg) = selection_style.bg {
                style = style.bg(bg);
            }
        }

        let w = usize::conv(self.list_area.width - self.x);
        self.x += self.buf.set_stringn(cx, cy, s, w, style).0 - cx;
    }
}
