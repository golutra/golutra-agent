//! Adaptive table layout with column and narrow key/value presentations.

use pulldown_cmark::Alignment;
use ratatui::{
    style::Style,
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

use super::{
    model::{MarkdownTable, RichText},
    theme,
    wrap::{hard_wrap_spans, line_width, prefix_lines, push_span, wrap_rich_text},
};

const COLUMN_GAP: usize = 2;
const MIN_COLUMN_WIDTH: usize = 7;

pub(super) fn render_table(
    table: &MarkdownTable,
    width: usize,
    base_style: Style,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let column_count = table
        .alignments
        .len()
        .max(table.header.len())
        .max(table.rows.iter().map(Vec::len).max().unwrap_or_default());
    if column_count == 0 {
        return Vec::new();
    }

    let gap_width = COLUMN_GAP.saturating_mul(column_count.saturating_sub(1));
    let content_width = width.saturating_sub(gap_width);
    if content_width < MIN_COLUMN_WIDTH.saturating_mul(column_count) {
        return render_records(table, column_count, width, base_style);
    }

    let mut widths = natural_column_widths(table, column_count);
    shrink_columns(&mut widths, content_width);
    render_columns(table, column_count, &widths, base_style)
}

fn render_columns(
    table: &MarkdownTable,
    column_count: usize,
    widths: &[usize],
    base_style: Style,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if !table.header.is_empty() {
        lines.extend(render_row(
            &table.header,
            widths,
            &table.alignments,
            true,
            base_style,
        ));
        lines.push(separator_line(widths, '━'));
    }

    for (row_index, row) in table.rows.iter().enumerate() {
        lines.extend(render_row(
            row,
            widths,
            &table.alignments,
            false,
            base_style,
        ));
        if row_index + 1 < table.rows.len() {
            lines.push(separator_line(widths, '─'));
        }
    }

    if lines.is_empty() && column_count > 0 {
        lines.push(Line::default());
    }
    lines
}

fn render_row(
    cells: &[RichText],
    widths: &[usize],
    alignments: &[Alignment],
    header: bool,
    base_style: Style,
) -> Vec<Line<'static>> {
    let wrapped = widths
        .iter()
        .enumerate()
        .map(|(column, width)| {
            let mut lines = cells.get(column).map_or_else(
                || vec![Line::default()],
                |cell| wrap_rich_text(cell, *width, base_style),
            );
            if header {
                for line in &mut lines {
                    for span in &mut line.spans {
                        span.style = span.style.patch(theme::table_header());
                    }
                }
            }
            lines
        })
        .collect::<Vec<_>>();
    let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);

    (0..height)
        .map(|row| {
            let mut spans = Vec::new();
            for (column, width) in widths.iter().copied().enumerate() {
                if column > 0 {
                    push_span(
                        &mut spans,
                        Span::styled(" ".repeat(COLUMN_GAP), theme::muted()),
                    );
                }
                let line = wrapped[column].get(row).cloned().unwrap_or_default();
                let alignment = alignments.get(column).copied().unwrap_or(Alignment::Left);
                spans.extend(align_line(line, width, alignment));
            }
            Line::from(spans)
        })
        .collect()
}

fn render_records(
    table: &MarkdownTable,
    column_count: usize,
    width: usize,
    base_style: Style,
) -> Vec<Line<'static>> {
    if table.rows.is_empty() {
        return table
            .header
            .iter()
            .flat_map(|cell| {
                let mut lines = wrap_rich_text(cell, width, base_style);
                for line in &mut lines {
                    for span in &mut line.spans {
                        span.style = span.style.patch(theme::table_header());
                    }
                }
                lines
            })
            .collect();
    }
    let records = &table.rows;
    let mut lines = Vec::new();
    for (record_index, record) in records.iter().enumerate() {
        if record_index > 0 {
            lines.push(Line::from(Span::styled(
                "─".repeat(width.min(24)),
                theme::muted(),
            )));
        }
        for column in 0..column_count {
            let label = table
                .header
                .get(column)
                .map(RichText::plain_text)
                .filter(|label| !label.trim().is_empty())
                .unwrap_or_else(|| format!("Column {}", column + 1));
            let prefix = format!("{}: ", label.trim());
            let prefix_width = UnicodeWidthStr::width(prefix.as_str());
            let empty = RichText::default();
            let value = record.get(column).unwrap_or(&empty);
            // 只剩一格时，双宽字素必须移到标签下方，不能越过终端右边界。
            let available = width.saturating_sub(prefix_width);
            let inline = (available > 0).then(|| wrap_rich_text(value, available, base_style));
            if let Some(value_lines) = inline
                && (available > 1 || value_lines.iter().all(|line| line.width() <= available))
            {
                lines.extend(prefix_lines(
                    value_lines,
                    vec![Span::styled(
                        prefix,
                        theme::muted().patch(theme::table_header()),
                    )],
                    vec![Span::raw(" ".repeat(prefix_width))],
                ));
            } else {
                lines.extend(hard_wrap_spans(
                    &[Span::styled(
                        label,
                        theme::muted().patch(theme::table_header()),
                    )],
                    width,
                ));
                if width >= 4 {
                    lines.extend(prefix_lines(
                        wrap_rich_text(value, width - 2, base_style),
                        vec![Span::raw("  ")],
                        vec![Span::raw("  ")],
                    ));
                } else {
                    lines.extend(wrap_rich_text(value, width, base_style));
                }
            }
        }
    }
    lines
}

fn natural_column_widths(table: &MarkdownTable, column_count: usize) -> Vec<usize> {
    (0..column_count)
        .map(|column| {
            table
                .header
                .get(column)
                .into_iter()
                .chain(table.rows.iter().filter_map(|row| row.get(column)))
                .map(rich_text_width)
                .max()
                .unwrap_or(MIN_COLUMN_WIDTH)
                .max(MIN_COLUMN_WIDTH)
        })
        .collect()
}

fn rich_text_width(text: &RichText) -> usize {
    text.lines
        .iter()
        .map(|line| {
            line.iter()
                .map(|run| UnicodeWidthStr::width(run.text.as_str()))
                .sum()
        })
        .max()
        .unwrap_or_default()
}

fn shrink_columns(widths: &mut [usize], target: usize) {
    if widths.iter().sum::<usize>() <= target {
        return;
    }
    // 找到不超预算的最大统一上限。原算法每次缩减最右侧的最高列，
    // 因此最后不足一轮的剩余格从左向右分给仍能增长的列。
    let capped_total = |cap| widths.iter().map(|&w| w.min(cap)).sum::<usize>();
    let mut low = MIN_COLUMN_WIDTH;
    let mut high = target;
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if capped_total(mid) <= target {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let mut extra = target.saturating_sub(capped_total(low));
    for w in widths.iter_mut().filter(|w| **w > low) {
        *w = low + usize::from(extra > 0);
        extra = extra.saturating_sub(1);
    }
}

fn separator_line(widths: &[usize], character: char) -> Line<'static> {
    let mut spans = Vec::new();
    for (column, width) in widths.iter().copied().enumerate() {
        if column > 0 {
            push_span(
                &mut spans,
                Span::styled(" ".repeat(COLUMN_GAP), theme::muted()),
            );
        }
        push_span(
            &mut spans,
            Span::styled(character.to_string().repeat(width), theme::muted()),
        );
    }
    Line::from(spans)
}

fn align_line(line: Line<'static>, width: usize, alignment: Alignment) -> Vec<Span<'static>> {
    let content_width = line_width(&line).min(width);
    let padding = width.saturating_sub(content_width);
    let (left, right) = match alignment {
        Alignment::Left | Alignment::None => (0, padding),
        Alignment::Center => (padding / 2, padding.saturating_sub(padding / 2)),
        Alignment::Right => (padding, 0),
    };
    let mut spans = Vec::new();
    if left > 0 {
        spans.push(Span::raw(" ".repeat(left)));
    }
    spans.extend(line.spans);
    if right > 0 {
        spans.push(Span::raw(" ".repeat(right)));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::super::{markdown::parse_markdown, model::MarkdownBlock};
    use super::*;

    #[test]
    fn property_column_allocation_matches_rightmost_maximum_reduction() {
        // 用小域穷举同宽、部分同宽、超预算和无需收缩的输入，保留旧算法作为独立规格。
        for mut code in 0..6usize.pow(4) {
            let mut initial = [MIN_COLUMN_WIDTH; 4];
            for w in &mut initial {
                *w += code % 6;
                code /= 6;
            }
            let mut expected = initial;
            for target in (4 * MIN_COLUMN_WIDTH..=initial.iter().sum::<usize>() + 1).rev() {
                if expected.iter().sum::<usize>() > target {
                    let i = (0..4).max_by_key(|&i| expected[i]).unwrap();
                    expected[i] -= 1;
                }
                let mut actual = initial;
                shrink_columns(&mut actual, target);
                assert_eq!(actual, expected, "{initial:?} {target}");
            }
        }
    }

    #[test]
    fn property_narrow_records_fit_double_width_values() {
        let ascii = parse_markdown("| A | B |\n| --- | --- |\n| ab | cd |");
        let MarkdownBlock::Table(table) = &ascii.blocks[0] else {
            panic!("table")
        };
        assert_eq!(render_table(table, 4, theme::body())[0].to_string(), "A: a");
        for name in ["A", "Name", "中文", "👩‍💻"] {
            let source = format!("| {name} | B |\n| --- | --- |\n| 中 | 好 |");
            let document = parse_markdown(&source);
            let MarkdownBlock::Table(table) = &document.blocks[0] else {
                panic!("table")
            };
            for width in 2..=20 {
                let lines = render_table(table, width, theme::body());
                assert!(
                    lines.iter().all(|line| line.width() <= width),
                    "{name} {width}"
                );
                for value in ['中', '好'] {
                    assert!(lines.iter().any(|line| line.to_string().contains(value)));
                }
            }
        }
    }

    #[test]
    fn wide_table_rows_never_cross_the_layout_width() {
        let document = parse_markdown(
            "| Name | Description |\n| --- | --- |\n| parser | semantic markdown parser |",
        );
        let MarkdownBlock::Table(table) = &document.blocks[0] else {
            panic!("expected table");
        };

        let lines = render_table(table, 32, theme::body());

        assert!(lines.iter().all(|line| line_width(line) <= 32));
        assert!(lines.iter().any(|line| line.to_string().contains('━')));
    }
}
