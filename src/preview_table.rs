//! Width-constrained, word-wrapping GFM table rendering for the Markdown preview pane.
//!
//! `egui_commonmark` renders Markdown tables using `egui::Grid` with `ui.horizontal(...)`
//! inside each cell, which disables text wrapping and causes wide tables to overflow past
//! the right edge of the preview pane. Splitting GFM tables out of the Markdown stream
//! lets us compute column widths that always fit inside the available preview width (via
//! water-filling allocation) and render each cell with explicit `TextWrapMode::Wrap` while
//! keeping full inline Markdown formatting (bold, code, links, WikiLinks, images) intact.

use egui_commonmark::{CommonMarkCache, CommonMarkViewer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnAlign {
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkdownTable {
    pub headers: Vec<String>,
    pub alignments: Vec<ColumnAlign>,
    pub rows: Vec<Vec<String>>,
    /// Exact original lines belonging to this table so reassembling the document
    /// after checkbox toggles in surrounding Markdown segments is lossless.
    pub raw_markdown: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewSegment {
    Markdown(String),
    Table(MarkdownTable),
}

/// Splits a Markdown document into alternating `Markdown` and GFM `Table` segments.
/// Tables inside fenced code blocks (`` ``` `` or `~~~`) are left untouched.
pub fn split_markdown_and_tables(md: &str) -> Vec<PreviewSegment> {
    let lines: Vec<&str> = md.split_inclusive('\n').collect();
    let mut segments: Vec<PreviewSegment> = Vec::new();
    let mut md_buf = String::new();
    let mut in_fence: Option<(char, usize)> = None;
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        let trimmed_line = strip_line_ending(line);

        if let Some((fence_ch, fence_len)) = in_fence {
            md_buf.push_str(line);
            if is_closing_fence(trimmed_line, fence_ch, fence_len) {
                in_fence = None;
            }
            i += 1;
            continue;
        }

        if let Some(fence) = parse_opening_fence(trimmed_line) {
            in_fence = Some(fence);
            md_buf.push_str(line);
            i += 1;
            continue;
        }

        // Check for GFM table: header row followed by valid delimiter row with matching column count.
        if i + 1 < lines.len() {
            let next_trimmed = strip_line_ending(lines[i + 1]);
            if let (Some(alignments), Some(headers)) = (
                parse_table_separator_line(next_trimmed),
                parse_table_row_cells(trimmed_line),
            ) {
                if !alignments.is_empty() && headers.len() == alignments.len() {
                    if !md_buf.is_empty() {
                        segments.push(PreviewSegment::Markdown(std::mem::take(&mut md_buf)));
                    }

                    let num_cols = alignments.len();
                    let mut raw_markdown = String::new();
                    raw_markdown.push_str(lines[i]);
                    raw_markdown.push_str(lines[i + 1]);

                    let mut rows = Vec::new();
                    let mut j = i + 2;
                    while j < lines.len() {
                        let row_raw = lines[j];
                        let row_trimmed = strip_line_ending(row_raw);
                        if row_trimmed.trim().is_empty()
                            || parse_opening_fence(row_trimmed).is_some()
                            || row_trimmed.trim_start().starts_with('#')
                            || !row_trimmed.contains('|')
                        {
                            break;
                        }
                        let Some(mut cells) = parse_table_row_cells(row_trimmed) else {
                            break;
                        };
                        cells.resize(num_cols, String::new());
                        rows.push(cells);
                        raw_markdown.push_str(row_raw);
                        j += 1;
                    }

                    segments.push(PreviewSegment::Table(MarkdownTable {
                        headers,
                        alignments,
                        rows,
                        raw_markdown,
                    }));
                    i = j;
                    continue;
                }
            }
        }

        md_buf.push_str(line);
        i += 1;
    }

    if !md_buf.is_empty() || segments.is_empty() {
        segments.push(PreviewSegment::Markdown(md_buf));
    }
    segments
}

/// Reassembles segments back into the full Markdown string (used after checkbox toggles).
pub fn reassemble_segments(segments: &[PreviewSegment]) -> String {
    let mut out = String::new();
    for seg in segments {
        match seg {
            PreviewSegment::Markdown(s) => out.push_str(s),
            PreviewSegment::Table(t) => out.push_str(&t.raw_markdown),
        }
    }
    out
}

fn strip_line_ending(line: &str) -> &str {
    let s = line.strip_suffix('\n').unwrap_or(line);
    s.strip_suffix('\r').unwrap_or(s)
}

fn parse_opening_fence(line: &str) -> Option<(char, usize)> {
    let bytes = line.as_bytes();
    let mut spaces = 0usize;
    while spaces < bytes.len() && spaces < 3 && bytes[spaces] == b' ' {
        spaces += 1;
    }
    let rest = &line[spaces..];
    let first = rest.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = rest.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    // Backtick info strings cannot contain backticks in CommonMark
    if first == '`' && rest[count..].contains('`') {
        return None;
    }
    Some((first, count))
}

fn is_closing_fence(line: &str, fence_ch: char, min_len: usize) -> bool {
    let bytes = line.as_bytes();
    let mut spaces = 0usize;
    while spaces < bytes.len() && spaces < 3 && bytes[spaces] == b' ' {
        spaces += 1;
    }
    let rest = &line[spaces..];
    let count = rest.chars().take_while(|&c| c == fence_ch).count();
    count >= min_len && rest[count..].trim().is_empty()
}

/// Parses a GFM table delimiter line (e.g. `| :--- | :---: | ---: |`) into column alignments.
fn parse_table_separator_line(line: &str) -> Option<Vec<ColumnAlign>> {
    let trimmed = line.trim();
    if !trimmed.contains('|') && !trimmed.contains('-') {
        return None;
    }
    // Require at least one pipe so a plain thematic break (`---`) is never treated as a 1-col table.
    if !trimmed.contains('|') {
        return None;
    }
    let raw_cells = split_unescaped_pipes(trimmed);
    if raw_cells.is_empty() {
        return None;
    }
    let mut alignments = Vec::with_capacity(raw_cells.len());
    for cell in raw_cells {
        let c = cell.trim();
        if c.is_empty() {
            return None;
        }
        let left_colon = c.starts_with(':');
        let right_colon = c.ends_with(':');
        let inner = c
            .strip_prefix(':')
            .unwrap_or(c);
        let inner = inner.strip_suffix(':').unwrap_or(inner);
        if inner.is_empty() || !inner.bytes().all(|b| b == b'-') {
            return None;
        }
        let align = match (left_colon, right_colon) {
            (true, true) => ColumnAlign::Center,
            (false, true) => ColumnAlign::Right,
            _ => ColumnAlign::Left,
        };
        alignments.push(align);
    }
    Some(alignments)
}

/// Splits a GFM table row into trimmed cell contents while respecting `\|` escapes and
/// inline code spans (`` `a|b` ``), and converting `<br>` tags into CommonMark hard breaks.
fn parse_table_row_cells(line: &str) -> Option<Vec<String>> {
    let trimmed = line.trim();
    if !trimmed.contains('|') {
        return None;
    }
    let raw = split_unescaped_pipes(trimmed);
    if raw.is_empty() {
        return None;
    }
    let cells = raw
        .into_iter()
        .map(|cell| normalize_cell_markdown(cell.trim()))
        .collect();
    Some(cells)
}

/// Splits `line` on `|` characters outside backtick code spans and not escaped by `\`,
/// stripping optional leading and trailing outer pipes.
fn split_unescaped_pipes(line: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = line.chars().collect();
    let mut idx = 0usize;
    let mut in_code_ticks: usize = 0;

    while idx < chars.len() {
        let ch = chars[idx];
        if ch == '`' {
            let mut count = 1usize;
            while idx + count < chars.len() && chars[idx + count] == '`' {
                count += 1;
            }
            if in_code_ticks == 0 {
                in_code_ticks = count;
            } else if in_code_ticks == count {
                in_code_ticks = 0;
            }
            for _ in 0..count {
                cur.push('`');
            }
            idx += count;
            continue;
        }
        if in_code_ticks == 0 && ch == '\\' && idx + 1 < chars.len() && chars[idx + 1] == '|' {
            cur.push('|');
            idx += 2;
            continue;
        }
        if in_code_ticks == 0 && ch == '|' {
            parts.push(std::mem::take(&mut cur));
            idx += 1;
            continue;
        }
        cur.push(ch);
        idx += 1;
    }
    parts.push(cur);

    // Strip leading/trailing empty segments caused by outer `| ... |`
    if line.starts_with('|') && !parts.is_empty() && parts.first().is_some_and(|s| s.is_empty()) {
        parts.remove(0);
    }
    if line.ends_with('|')
        && !line.ends_with("\\|")
        && !parts.is_empty()
        && parts.last().is_some_and(|s| s.is_empty())
    {
        parts.pop();
    }
    parts
}

/// Replaces HTML `<br>`, `<br/>`, `<br />` tags (case-insensitive) inside table cells
/// with CommonMark hard line breaks (`"  \n"`).
fn normalize_cell_markdown(cell: &str) -> String {
    if !cell.contains('<') {
        return cell.to_string();
    }
    let mut out = String::with_capacity(cell.len());
    let bytes = cell.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some(close_rel) = cell[i..].find('>') {
                let tag = &cell[i + 1..i + close_rel];
                let compact: String = tag.chars().filter(|c| !c.is_whitespace()).collect();
                if compact.eq_ignore_ascii_case("br") || compact.eq_ignore_ascii_case("br/") {
                    out.push_str("  \n");
                    i += close_rel + 1;
                    continue;
                }
            }
        }
        let ch = cell[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Estimates the natural single-line display width (in logical points) of a table cell,
/// ignoring hidden Markdown link destinations like `(https://...)`.
fn estimate_cell_natural_width(cell: &str, font_size: f32) -> f32 {
    let mut max_line_w = 0.0f32;
    for raw_line in cell.split('\n') {
        let visible = strip_link_targets_for_width(raw_line);
        let mut w = 0.0f32;
        for ch in visible.chars() {
            if ch.is_ascii() {
                w += font_size * 0.62;
            } else {
                w += font_size * 1.05;
            }
        }
        if w > max_line_w {
            max_line_w = w;
        }
    }
    max_line_w + 10.0
}

fn strip_link_targets_for_width(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '[' {
            if let Some(close_bracket) = chars[i + 1..].iter().position(|&c| c == ']') {
                let cb = i + 1 + close_bracket;
                if cb + 1 < chars.len() && chars[cb + 1] == '(' {
                    if let Some(close_paren) = chars[cb + 2..].iter().position(|&c| c == ')') {
                        for &c in &chars[i + 1..cb] {
                            out.push(c);
                        }
                        i = cb + 2 + close_paren + 1;
                        continue;
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Computes per-column logical pixel widths that ALWAYS fit within `available_width`.
///
/// Uses water-filling allocation so narrow columns (like IDs or short statuses) keep their
/// natural width while wide columns share the remaining width proportionally and wrap neatly.
pub fn compute_column_widths(
    table: &MarkdownTable,
    available_width: f32,
    col_gap: f32,
    font_size: f32,
) -> Vec<f32> {
    let num_cols = table.headers.len();
    if num_cols == 0 {
        return Vec::new();
    }

    let total_gaps = col_gap * (num_cols.saturating_sub(1) as f32);
    let content_width = (available_width - total_gaps).max(1.0);
    let min_col_floor = (content_width / num_cols as f32).min(48.0).max(1.0);

    let mut ideal = vec![min_col_floor; num_cols];
    for (c, header) in table.headers.iter().enumerate() {
        ideal[c] = ideal[c].max(estimate_cell_natural_width(header, font_size));
    }
    for row in &table.rows {
        for (c, cell) in row.iter().enumerate().take(num_cols) {
            ideal[c] = ideal[c].max(estimate_cell_natural_width(cell, font_size));
        }
    }

    let total_ideal: f32 = ideal.iter().sum();
    if total_ideal <= content_width {
        return ideal;
    }

    // Water-filling: lock columns whose ideal width is already smaller than their proportional
    // share (or equal to the floor), then redistribute remaining space to wider columns.
    let mut widths = vec![0.0f32; num_cols];
    let mut locked = vec![false; num_cols];
    let mut remaining = content_width;

    for _ in 0..num_cols {
        let unlocked_ideal_sum: f32 = ideal
            .iter()
            .enumerate()
            .filter(|&(c, _)| !locked[c])
            .map(|(_, &w)| w)
            .sum();
        if unlocked_ideal_sum <= 0.0 {
            break;
        }
        let mut changed = false;
        for c in 0..num_cols {
            if locked[c] {
                continue;
            }
            let share = remaining * (ideal[c] / unlocked_ideal_sum);
            if ideal[c] <= share {
                widths[c] = ideal[c];
                locked[c] = true;
                remaining = (remaining - widths[c]).max(0.0);
                changed = true;
            } else if share < min_col_floor {
                widths[c] = min_col_floor;
                locked[c] = true;
                remaining = (remaining - widths[c]).max(0.0);
                changed = true;
            }
        }
        if !changed {
            for c in 0..num_cols {
                if !locked[c] {
                    widths[c] = remaining * (ideal[c] / unlocked_ideal_sum);
                    locked[c] = true;
                }
            }
            break;
        }
    }

    // Clamp against floating-point overshoot so `sum(widths) + total_gaps <= available_width`.
    let sum: f32 = widths.iter().sum();
    if sum > content_width && sum > 0.0 {
        let scale = content_width / sum;
        for w in &mut widths {
            *w *= scale;
        }
    }
    widths
}

/// Renders a GFM table constrained to `available_width` with per-cell line wrapping.
pub fn show_wrapped_table(
    ui: &mut egui::Ui,
    cache: &mut CommonMarkCache,
    table: &MarkdownTable,
    table_idx: usize,
    available_width: f32,
) {
    let num_cols = table.headers.len();
    if num_cols == 0 {
        return;
    }

    let frame = egui::Frame::group(ui.style());
    let col_gap = 10.0f32;
    let frame_overhead = frame.inner_margin.sum().x + 6.0;
    let inner_avail = (available_width - frame_overhead).max(40.0);
    let body_font_size = ui.text_style_height(&egui::TextStyle::Body).max(12.0);
    let col_widths = compute_column_widths(table, inner_avail, col_gap, body_font_size);

    ui.add_space(4.0);
    frame.show(ui, |ui| {
        ui.set_max_width(inner_avail);
        egui::Grid::new(("preview_wrapped_table", table_idx))
            .striped(true)
            .num_columns(num_cols)
            .min_col_width(0.0)
            .spacing(egui::vec2(col_gap, 6.0))
            .show(ui, |ui| {
                // Header row
                let header_color = ui.visuals().strong_text_color();
                for (c, cell) in table.headers.iter().enumerate() {
                    let col_w = col_widths[c].max(1.0);
                    let align = column_align_to_egui(table.alignments[c]);
                    ui.push_id(("h", c), |ui| {
                        render_wrapped_cell(ui, cache, cell, col_w, align, Some(header_color));
                    });
                }
                ui.end_row();

                // Body rows
                for (r, row) in table.rows.iter().enumerate() {
                    for (c, cell) in row.iter().enumerate().take(num_cols) {
                        let col_w = col_widths[c].max(1.0);
                        let align = column_align_to_egui(table.alignments[c]);
                        ui.push_id(("r", r, c), |ui| {
                            render_wrapped_cell(ui, cache, cell, col_w, align, None);
                        });
                    }
                    ui.end_row();
                }
            });
    });
    ui.add_space(6.0);
}

fn column_align_to_egui(align: ColumnAlign) -> egui::Align {
    match align {
        ColumnAlign::Left => egui::Align::LEFT,
        ColumnAlign::Center => egui::Align::Center,
        ColumnAlign::Right => egui::Align::RIGHT,
    }
}

fn render_wrapped_cell(
    ui: &mut egui::Ui,
    cache: &mut CommonMarkCache,
    cell_md: &str,
    col_w: f32,
    align: egui::Align,
    override_color: Option<egui::Color32>,
) {
    ui.allocate_ui_with_layout(egui::vec2(col_w, 0.0), egui::Layout::top_down(align), |ui| {
        ui.set_min_width(col_w);
        ui.set_max_width(col_w);
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
        if let Some(color) = override_color {
            ui.visuals_mut().override_text_color = Some(color);
        }
        if cell_md.is_empty() {
            ui.label("");
        } else {
            CommonMarkViewer::new()
                .max_image_width(Some(col_w.floor().max(1.0) as usize))
                .show(ui, cache, cell_md);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_markdown_and_gfm_table_losslessly() {
        let md = "# Title\n\n| Name | Description |\n| :--- | ---: |\n| A | Very long description |\n| B | `x|y` and a\\|b |\n\n- [ ] task\n";
        let segs = split_markdown_and_tables(md);
        assert_eq!(segs.len(), 3);
        match &segs[1] {
            PreviewSegment::Table(t) => {
                assert_eq!(t.headers, vec!["Name", "Description"]);
                assert_eq!(t.alignments, vec![ColumnAlign::Left, ColumnAlign::Right]);
                assert_eq!(t.rows.len(), 2);
                assert_eq!(t.rows[0], vec!["A", "Very long description"]);
                assert_eq!(t.rows[1], vec!["B", "`x|y` and a|b"]);
            }
            other => panic!("expected table segment, got {other:?}"),
        }
        assert_eq!(reassemble_segments(&segs), md);
    }

    #[test]
    fn ignores_pipe_tables_inside_fenced_code_blocks() {
        let md = "```markdown\n| A | B |\n| --- | --- |\n| 1 | 2 |\n```\n";
        let segs = split_markdown_and_tables(md);
        assert_eq!(segs.len(), 1);
        assert!(matches!(segs[0], PreviewSegment::Markdown(_)));
        assert_eq!(reassemble_segments(&segs), md);
    }

    #[test]
    fn converts_br_tags_in_table_cells_to_hard_breaks() {
        let md = "| Col |\n| --- |\n| line1<br>line2<br />line3 |\n";
        let segs = split_markdown_and_tables(md);
        match &segs[0] {
            PreviewSegment::Table(t) => {
                assert_eq!(t.rows[0][0], "line1  \nline2  \nline3");
            }
            other => panic!("expected table segment, got {other:?}"),
        }
    }

    #[test]
    fn compute_column_widths_always_fits_within_available_width() {
        let table = MarkdownTable {
            headers: vec!["ID".into(), "Summary".into(), "Detailed Notes".into()],
            alignments: vec![ColumnAlign::Left; 3],
            rows: vec![vec![
                "1".into(),
                "This is a very long summary column that would otherwise overflow the preview pane horizontally".into(),
                "日本語の長い説明文もプレビュー領域の横幅に収まるように自動で折り返される必要があります".into(),
            ]],
            raw_markdown: String::new(),
        };
        let avail = 360.0;
        let gap = 10.0;
        let widths = compute_column_widths(&table, avail, gap, 14.0);
        assert_eq!(widths.len(), 3);
        let total = widths.iter().sum::<f32>() + gap * 2.0;
        assert!(
            total <= avail + 0.01,
            "table total width {total} must fit within available width {avail}"
        );
        // Narrow ID column should remain smaller than the long text columns
        assert!(widths[0] < widths[1]);
        assert!(widths[0] < widths[2]);
    }

    #[test]
    fn wrapped_table_renders_within_preview_width_and_wraps_tall() {
        let md = "| Key | Value | Notes |\n| --- | --- | --- |\n| k1 | This is a long English value with many words that must wrap inside the preview width | Another long column with plenty of content so that wrapping definitely increases row height |\n";
        let segs = split_markdown_and_tables(md);
        let PreviewSegment::Table(table) = &segs[0] else {
            panic!("expected table");
        };

        let ctx = egui::Context::default();
        let mut cache = CommonMarkCache::default();
        let avail_w = 300.0;
        let mut table_rect = egui::Rect::NOTHING;

        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(avail_w, 600.0),
                )),
                ..Default::default()
            },
            |ui| {
                let resp = ui.scope(|ui| {
                    ui.set_max_width(avail_w);
                    show_wrapped_table(ui, &mut cache, table, 0, avail_w);
                });
                table_rect = resp.response.rect;
            },
        );
        out.textures_delta.clear();

        assert!(
            table_rect.width() <= avail_w + 4.0,
            "rendered table width {} should stay within preview width {}",
            table_rect.width(),
            avail_w
        );
        // Header + wrapped body row must be taller than 2 single unwrapped lines (~40px)
        assert!(
            table_rect.height() > 60.0,
            "wide table should wrap onto multiple lines (got height {})",
            table_rect.height()
        );
    }
}
