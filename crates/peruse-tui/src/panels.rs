//! The two panels at the side of the grid: the metadata panel that the key `m`
//! opens, and the column statistics panel that the key `i` opens.

use peruse_core::model::Align;
use peruse_core::source::human_count;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::{Block, Widget};

use crate::app::App;
use crate::paint::Paint;
use crate::text;

/// Draws the border and the title of a panel. Gives the area inside the border.
fn frame(buf: &mut Buffer, area: Rect, title: &str, app: &App, p: &Paint) -> Rect {
    let t = &app.theme;
    Block::bordered()
        .title(format!(" {title} "))
        .border_style(p.on(t.border, t.bg))
        .title_style(p.bold(p.on(t.accent, t.bg)))
        .style(p.on(t.fg, t.bg))
        .render(area, buf);
    Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    }
}

/// Draws one row of a label and a value. The label always has the same width,
/// so each value starts at the same position.
fn kv(buf: &mut Buffer, area: Rect, y: u16, label: &str, value: &str, p: &Paint, app: &App) {
    if y >= area.bottom() {
        return;
    }
    let t = &app.theme;
    let lw = 15usize.min(area.width as usize / 2);
    buf.set_stringn(
        area.x,
        y,
        text::fit(label, lw, Align::Left),
        lw,
        p.on(t.dim, t.bg),
    );
    let vx = area.x.saturating_add(lw as u16).saturating_add(1);
    let vw = area.right().saturating_sub(vx) as usize;
    if vw > 0 {
        // The smallest value and the largest value of a column come from the
        // data, and a value can hold a line end or a tab. The grid writes such
        // a character as a visible mark, and the panel must say the same.
        buf.set_stringn(
            vx,
            y,
            text::truncate(&text::sanitize(value), vw),
            vw,
            p.on(t.fg, t.bg),
        );
    }
}

/// Gives the end of a text that fits in `w` columns, with an ellipsis in
/// front when the text is too long.
fn keep_end(s: &str, w: usize) -> String {
    if text::width(s) <= w || w == 0 {
        return s.to_string();
    }
    let mut out: Vec<char> = Vec::new();
    let mut used = 1;
    for c in s.chars().rev() {
        let cw = text::width(c.encode_utf8(&mut [0; 4]));
        if used + cw > w {
            break;
        }
        used += cw;
        out.push(c);
    }
    out.push('…');
    out.into_iter().rev().collect()
}

/// Draws the title of a section of a panel.
fn section(buf: &mut Buffer, area: Rect, y: u16, title: &str, p: &Paint, app: &App) {
    if y >= area.bottom() {
        return;
    }
    let t = &app.theme;
    buf.set_stringn(
        area.x,
        y,
        text::fit(title, area.width as usize, Align::Left),
        area.width as usize,
        p.bold(p.on(t.accent, t.bg)),
    );
}

/// Writes a short text along the bottom edge of a panel.
pub fn note(buf: &mut Buffer, area: Rect, app: &App, p: &Paint, text: &str) {
    if area.height < 2 || area.width < 6 {
        return;
    }
    let t = &app.theme;
    let w = area.width.saturating_sub(4) as usize;
    buf.set_stringn(
        area.x + 2,
        area.bottom().saturating_sub(1),
        crate::text::truncate(text, w),
        w,
        p.on(t.warn, t.bg),
    );
}

/// One line of the list of columns in the metadata panel.
struct ColRow {
    /// The level: 0 for a column of the file, 1 for a field of a structure.
    depth: usize,
    /// The name that the line shows.
    name: String,
    /// The name that the footer of a Parquet file uses for this value. For a
    /// field of a structure, that name is the path, such as `actor.login`.
    path: String,
    /// The family of values, for the color.
    kind: peruse_core::CellKind,
    /// The short form of the type.
    short_type: String,
}

/// Builds the list of columns that the metadata panel draws, and gives the
/// position of the column under the cursor in that list.
///
/// The column under the cursor also shows its fields, when it holds a
/// structure. A file of JSON events holds a column `actor` with five fields
/// inside it, and the panel would say nothing about them.
///
/// Only the column under the cursor opens. A file can hold hundreds of
/// columns, and a list that opened each of them would be too long to read.
/// The user looks at one column at a time.
fn column_rows(app: &App) -> (Vec<ColRow>, usize) {
    let mut rows = Vec::with_capacity(app.schema.len() + 8);
    let mut at = 0;
    for (i, col) in app.schema.columns.iter().enumerate() {
        if i == app.cursor_col {
            at = rows.len();
        }
        rows.push(ColRow {
            depth: 0,
            name: col.name.clone(),
            path: col.name.clone(),
            kind: col.kind,
            short_type: col.short_type(),
        });
        if i == app.cursor_col {
            for f in peruse_core::model::struct_fields(&col.sql_type) {
                rows.push(ColRow {
                    depth: 1,
                    name: f.name.clone(),
                    // A Parquet footer names a leaf by its path.
                    path: format!("{}.{}", col.name, f.name),
                    kind: f.kind,
                    short_type: f.short_type(),
                });
            }
        }
    }
    (rows, at)
}

/// Gives a count of rows as a `u16`, for the arithmetic of the layout.
///
/// A screen has fewer than 65536 rows, so a count above that limit stays at the
/// limit. The layout then gives the part all the room there is.
fn as_rows(n: usize) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

/// The rows that the metadata panel keeps for the list of columns.
///
/// The list is the part that the user reads at each move of the cursor, so it
/// takes these rows before the summary takes any.
const COLUMN_LIST_MIN: u16 = 4;
/// The rows above the list of columns: one blank row and the title.
const COLUMN_LIST_HEAD: u16 = 2;

/// How the metadata panel divides the rows inside its border.
struct MetaPlan {
    /// The count of rows of the summary to write.
    summary: u16,
    /// The rows for the list of columns. The row that says how many columns
    /// are outside the window is one of them.
    list: u16,
    /// `true` when rows stay free after the list, for the read expression.
    reads_as: bool,
}

/// Divides the rows inside the border of the metadata panel.
///
/// The summary and the read expression have an end, and the list of columns has
/// none. A short panel therefore gives the list its minimum first, and a tall
/// panel writes the whole summary and the read expression as well.
fn plan_meta(height: u16, summary: u16, columns: u16, read_lines: u16) -> MetaPlan {
    let room = height.saturating_sub(COLUMN_LIST_HEAD + COLUMN_LIST_MIN);
    let summary = summary.min(room);
    let list = height.saturating_sub(summary + COLUMN_LIST_HEAD);
    // The read expression needs a blank row, a title and one row of its own.
    // It comes last, so it appears only when the whole list of columns is on
    // the screen and rows stay free after it.
    let reads_as = read_lines > 0 && list >= columns.saturating_add(3);
    MetaPlan {
        summary,
        list: if reads_as { columns } else { list },
        reads_as,
    }
}

/// The rows that the list of columns keeps between the cursor and each end of
/// the window, when the window has the room. A text editor does the same, so
/// the user always sees some names before and after the column under the cursor.
const LIST_MARGIN: usize = 3;

/// Gives the first row of the window on the list of columns.
///
/// `prev` is the first row of the last frame. The window stays where it was
/// while the rows from `at` to `last` are inside it, at `LIST_MARGIN` rows or
/// more from each end. Otherwise it moves the smallest distance that puts them
/// there again. The names on the screen therefore stay still while the cursor
/// moves through them, and the eye can read the list during a turn of the wheel.
///
/// A window that cannot hold all of the rows from `at` to `last` keeps `at`.
fn list_window(prev: usize, n: usize, window: usize, at: usize, last: usize) -> usize {
    if window == 0 || n <= window {
        return 0;
    }
    let max_start = n - window;
    // A small window cannot keep the full margin on the two sides.
    let margin = LIST_MARGIN.min(window.saturating_sub(1) / 2);
    let mut start = prev.min(max_start);
    // The end of the rows that must show, and its margin, inside the window.
    let want_end = last.min(at + window - 1).saturating_add(margin).min(n - 1);
    if want_end >= start + window {
        start = want_end + 1 - window;
    }
    // The start of the rows that must show, and its margin. This test comes
    // second, so `at` wins when the two cannot both hold.
    let want_start = at.saturating_sub(margin);
    if want_start < start {
        start = want_start;
    }
    start.min(max_start)
}

/// Draws the metadata panel.
///
/// The panel divides the room it has: see [`plan_meta`]. A short panel writes
/// fewer rows of the summary and no read expression, and a tall panel writes
/// each part in full.
pub fn draw_meta(buf: &mut Buffer, area: Rect, app: &App, p: &Paint) {
    // The layout gives an area with no room when the terminal is very small.
    // Peruse cannot draw in such an area.
    if area.width == 0 || area.height == 0 {
        return;
    }
    let inner = frame(buf, area, "metadata", app, p);
    let t = &app.theme;
    let mut y = inner.y;

    let Some(meta) = &app.meta else {
        // The border takes two rows, so a panel area of one row leaves an inside
        // area of no rows, and `inner.y` is then the row below the panel. The
        // other writers in this module test the row already.
        if y < inner.bottom() {
            buf.set_stringn(inner.x, y, "reading…", inner.width as usize, p.on(t.dim, t.bg));
        }
        return;
    };

    let mut summary = meta.summary_rows();
    // A file from a network drive opens from a copy on the local disk. The
    // panel names both, so that the user knows where the rows come from.
    //
    // A path that is too long loses its start and keeps its end, because the
    // end names the file.
    if let Some(copy) = &app.source.local_copy {
        let w = (inner.width as usize).saturating_sub(15usize.min(inner.width as usize / 2) + 1);
        summary.insert(0, ("source".into(), keep_end(&app.source.input, w)));
        summary.insert(1, ("local copy".into(), keep_end(copy, w)));
    }
    let (rows, at) = column_rows(app);
    let read_lines = text::wrap(&app.read_expr, inner.width as usize);
    let plan = plan_meta(
        inner.height,
        as_rows(summary.len()),
        as_rows(rows.len()),
        as_rows(read_lines.len()),
    );

    for (k, v) in summary.into_iter().take(plan.summary as usize) {
        kv(buf, inner, y, &k, &v, p, app);
        y += 1;
    }

    y += 1;
    section(buf, inner, y, "columns", p, app);
    y += 1;

    // The list follows the cursor of the grid. The panel therefore needs no
    // keys of its own: the keys h and l scroll the panel and the grid.
    //
    // The read expression takes the last rows, so the list stops above it.
    let bottom = y.saturating_add(plan.list).min(inner.bottom());
    let rows_left = bottom.saturating_sub(y) as usize;
    let n = rows.len();
    // A list that is longer than the room keeps its last row for the count of
    // the columns that are outside the window. With one row only, the name of
    // the column is more use than that count.
    let window = if n > rows_left && rows_left > 1 {
        rows_left.saturating_sub(1)
    } else {
        n.min(rows_left)
    };
    // The fields of a structure under the cursor come after its row. Keep them
    // on the screen with it, when the window has the room.
    // A file with no columns gives an empty list.
    let after = rows.get(at + 1..).unwrap_or(&[]);
    let fields = after.iter().take_while(|r| r.depth > 0).count();
    let start = list_window(app.meta_list_top.get(), n, window, at, at + fields);
    app.meta_list_top.set(start);

    let num_rows = meta.parquet.as_ref().map(|pq| pq.num_rows).unwrap_or(0);
    for row in rows.iter().skip(start).take(window) {
        if y >= bottom {
            break;
        }
        let focused = row.depth == 0 && row.path == rows[at].path;
        let bg = if focused { t.cursor_row } else { t.bg };
        buf.set_stringn(
            inner.x,
            y,
            " ".repeat(inner.width as usize),
            inner.width as usize,
            p.bg(bg),
        );

        let inner_w = inner.width as usize;
        if inner_w == 0 {
            y += 1;
            continue;
        }
        let name_w = inner_w.saturating_sub(20).max(6).min(inner_w);
        let style = crate::grid::kind_color(t, row.kind);
        let name_style = if focused {
            p.bold(p.on(style, bg))
        } else {
            p.on(style, bg)
        };
        // A field of a structure moves to the right, so the eye sees that it
        // belongs to the column above it.
        let label = format!("{}{}", "  ".repeat(row.depth), row.name);
        let name_max = name_w.min(inner.right().saturating_sub(inner.x) as usize);
        buf.set_stringn(
            inner.x,
            y,
            text::fit(&label, name_max, Align::Left),
            name_max,
            name_style,
        );

        // For a Parquet file, the NULL count from the footer is exact and
        // costs almost no time. The footer names a field of a structure by
        // its path, so a field finds its own count.
        //
        // For a CSV file and a JSON file, the footer holds nothing. The panel
        // shows the type instead, and it does not show an estimate.
        let nulls = meta
            .columns
            .iter()
            .find(|c| c.name == row.path)
            .and_then(|c| c.null_count)
            .filter(|_| num_rows > 0)
            .map(|nulls| format!("{:.0}% null", nulls as f64 * 100.0 / num_rows as f64));

        let right = nulls.unwrap_or_else(|| row.short_type.clone());
        let rx = inner.x.saturating_add(name_max as u16).saturating_add(1);
        let rw = inner.right().saturating_sub(rx) as usize;
        if rw > 0 {
            buf.set_stringn(
                rx,
                y,
                text::fit(&right, rw, Align::Right),
                rw,
                p.on(t.dim, bg),
            );
        }
        y += 1;
    }

    // Say how many columns are outside the window. A file with 400 columns
    // shows about fifteen of them, and the user must know that.
    if window < n && y < bottom {
        let above = start;
        let below = n - (start + window);
        let more = match (above, below) {
            (0, b) => format!("… {b} more below"),
            (a, 0) => format!("… {a} more above"),
            (a, b) => format!("… {a} above, {b} below"),
        };
        buf.set_stringn(inner.x, y, &more, inner.width as usize, p.on(t.dim, t.bg));
        y += 1;
    }

    // The call that reads the same rows outside Peruse. The user can look at
    // the data and then write a script with these options. The user does not
    // need to find the options of the sniffer again.
    if plan.reads_as {
        y += 1;
        if y + 1 < inner.bottom() {
            section(buf, inner, y, "reads as", p, app);
            y += 1;
            for line in &read_lines {
                if y >= inner.bottom() {
                    break;
                }
                buf.set_stringn(inner.x, y, line, inner.width as usize, p.on(t.lit, t.bg));
                y += 1;
            }
        }
    }
}

/// Gives the rows that the statistics of the column under the cursor need,
/// inside the border of the panel.
///
/// The stacked view asks for this count before it divides the side pane. The
/// statistics have an end, so the metadata can keep each row that is left.
///
/// This function must agree with [`draw_stats`]: a row that one of the two adds
/// the other one adds as well.
pub fn stats_content_height(app: &App) -> u16 {
    let Some(s) = app.stats() else {
        // The answer of the engine is not here yet, and the panel shows the
        // word "computing" on one row.
        return 1;
    };
    // Ask for the count, and do not build the rows. This function runs at each
    // frame, and `rows` allocates a text for each row.
    let mut h = as_rows(s.row_count());
    // A blank row, the title, the chart, and the two ends of the range.
    if s.histogram.is_some() {
        h = h.saturating_add(4);
    }
    if !s.top.is_empty() {
        h = if s.top.iter().all(|(_, n)| *n <= 1) {
            // A blank row and the note that each value occurs one time.
            h.saturating_add(2)
        } else {
            // A blank row, the title, and one row for each value.
            h.saturating_add(2).saturating_add(as_rows(s.top.len()))
        };
    }
    // A blank row and the note about the filter.
    if app.view.filter.is_some() {
        h = h.saturating_add(2);
    }
    h
}

/// Draws the column statistics panel.
pub fn draw_stats(buf: &mut Buffer, area: Rect, app: &App, p: &Paint) {
    // The layout gives an area with no room when the terminal is very small.
    // Peruse cannot draw in such an area.
    if area.width == 0 || area.height == 0 {
        return;
    }
    let title = app
        .schema
        .columns
        .get(app.cursor_col)
        .map(|c| c.name.clone())
        .unwrap_or_else(|| "column".into());
    let inner = frame(buf, area, &title, app, p);
    let t = &app.theme;
    let mut y = inner.y;

    let Some(s) = app.stats() else {
        // The border takes two rows, so a panel area of one row leaves an inside
        // area of no rows, and `inner.y` is then the row below the panel.
        if y < inner.bottom() {
            buf.set_stringn(inner.x, y, "computing…", inner.width as usize, p.on(t.dim, t.bg));
        }
        return;
    };

    for (k, v) in s.rows() {
        kv(buf, inner, y, &k, &v, p, app);
        y += 1;
    }

    if let Some(h) = &s.histogram {
        y += 1;
        section(buf, inner, y, "distribution", p, app);
        y += 1;
        if y < inner.bottom() {
            let spark = h.sparkline();
            buf.set_stringn(
                inner.x,
                y,
                text::truncate(&spark, inner.width as usize),
                inner.width as usize,
                p.on(t.accent, t.bg),
            );
            y += 1;
        }
        if y < inner.bottom() {
            let lo = format!("{:.6}", h.lo);
            let hi = format!("{:.6}", h.hi);
            let lo = lo.trim_end_matches('0').trim_end_matches('.').to_string();
            let hi = hi.trim_end_matches('0').trim_end_matches('.').to_string();
            let w = inner.width as usize;
            let gap = w.saturating_sub(text::width(&lo) + text::width(&hi));
            let line = format!("{lo}{}{hi}", " ".repeat(gap));
            buf.set_stringn(inner.x, y, text::truncate(&line, w), w, p.on(t.dim, t.bg));
            y += 1;
        }
    }

    // In a column of keys, each frequent value has the count 1. A row of
    // full bars would show a frequency that the data does not have.
    if s.top.iter().all(|(_, n)| *n <= 1) && !s.top.is_empty() {
        y += 1;
        if y < inner.bottom() {
            buf.set_stringn(
                inner.x,
                y,
                text::truncate("every sampled value occurs once", inner.width as usize),
                inner.width as usize,
                p.on(t.dim, t.bg),
            );
            // Step past the note. The note about the filter comes after it,
            // and that note needs a blank row above it.
            y += 1;
        }
    } else if !s.top.is_empty() {
        y += 1;
        section(buf, inner, y, "most common", p, app);
        y += 1;
        let max = s.top.iter().map(|(_, n)| *n).max().unwrap_or(1).max(1);
        for (val, n) in &s.top {
            if y >= inner.bottom() {
                break;
            }
            let label = match val {
                None => "NULL".to_string(),
                Some(v) => text::sanitize(v),
            };
            let label_style: Style = match val {
                None => p.on(t.null, t.bg),
                Some(_) => p.on(t.fg, t.bg),
            };
            let inner_w = inner.width as usize;
            if inner_w == 0 {
                y += 1;
                continue;
            }
            let count = human_count(*n);
            let count_w = text::width(&count);
            let bar_w = 10usize;
            let name_w = inner_w
                .saturating_sub(bar_w + count_w + 2)
                .max(4)
                .min(inner_w);
            let name_max = name_w.min(inner.right().saturating_sub(inner.x) as usize);

            buf.set_stringn(
                inner.x,
                y,
                text::fit(&label, name_max, Align::Left),
                name_max,
                label_style,
            );
            let bar_x = inner.x.saturating_add(name_max as u16).saturating_add(1);
            let bar_max = bar_w.min(inner.right().saturating_sub(bar_x) as usize);
            if bar_max > 0 {
                let filled = ((*n as f64 / max as f64) * bar_w as f64).round() as usize;
                let bar = format!("{}{}", "▇".repeat(filled), " ".repeat(bar_w - filled));
                buf.set_stringn(bar_x, y, &bar, bar_max, p.on(t.accent, t.bg));
            }
            let count_x = bar_x.saturating_add(bar_w as u16).saturating_add(1);
            let count_max = count_w.min(inner.right().saturating_sub(count_x) as usize);
            if count_max > 0 {
                buf.set_stringn(count_x, y, &count, count_max, p.on(t.dim, t.bg));
            }
            y += 1;
        }
    }

    // With a filter, the statistics describe the rows that the filter keeps.
    // The user can forget that, so the panel gives a note.
    if app.view.filter.is_some() && y < inner.bottom() {
        y += 1;
        if y < inner.bottom() {
            buf.set_stringn(
                inner.x,
                y,
                text::truncate("↑ over filtered rows only", inner.width as usize),
                inner.width as usize,
                p.on(t.warn, t.bg),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_of_columns_stays_still_while_the_cursor_moves_inside_it() {
        // 40 columns and a window of 10. The cursor moves from row 3 to row 6,
        // which is inside the margin of the window: the window must not move.
        let mut start = 0;
        for at in 0..=6 {
            start = list_window(start, 40, 10, at, at);
            assert_eq!(start, 0, "the window moved with the cursor at {at}");
        }
        // Row 7 comes inside the margin at the bottom, so the window moves one
        // row, and not to put the cursor in the middle.
        assert_eq!(list_window(0, 40, 10, 7, 7), 1);
        // Back up through the window: it stays until the margin at the top.
        let mut start = 20;
        for at in (23..=26).rev() {
            start = list_window(start, 40, 10, at, at);
            assert_eq!(start, 20, "the window moved with the cursor at {at}");
        }
        assert_eq!(list_window(20, 40, 10, 22, 22), 19);
    }

    #[test]
    fn the_window_of_the_list_keeps_the_cursor_and_stays_inside_the_list() {
        for n in 0..30 {
            for window in 0..12 {
                for prev in 0..32 {
                    for at in 0..n {
                        let start = list_window(prev, n, window, at, at);
                        if window == 0 || n <= window {
                            assert_eq!(start, 0);
                            continue;
                        }
                        assert!(start + window <= n, "past the end: n {n} w {window} at {at}");
                        assert!(
                            start <= at && at < start + window,
                            "the cursor is outside: n {n} w {window} prev {prev} at {at}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_window_shows_the_fields_of_a_structure_under_the_cursor() {
        // The cursor is on row 5 and its structure has fields on rows 6 to 9.
        let start = list_window(0, 40, 10, 5, 9);
        assert!(start + 10 > 9, "a field is outside the window");
        assert!(start <= 5, "the column itself is outside the window");
        // A structure with more fields than the window keeps its own row.
        let start = list_window(0, 40, 10, 5, 30);
        assert!(start <= 5 && 5 < start + 10);
    }

    #[test]
    fn a_tall_panel_writes_the_whole_summary_and_the_read_expression() {
        // 41 rows inside the border, a summary of 8 rows, 4 columns, and a read
        // call of 3 lines.
        let plan = plan_meta(41, 8, 4, 3);
        assert_eq!(plan.summary, 8, "a tall panel cuts nothing");
        assert_eq!(plan.list, 4, "the list needs no more rows than it has columns");
        assert!(plan.reads_as, "rows stay free, so the read call fits");
    }

    #[test]
    fn a_short_panel_keeps_rows_for_the_list_of_columns() {
        let plan = plan_meta(8, 8, 40, 3);
        assert_eq!(plan.summary, 2, "the summary gives its rows to the list");
        assert_eq!(plan.list, COLUMN_LIST_MIN);
        assert!(!plan.reads_as, "no room for the read call");
    }

    #[test]
    fn a_long_list_of_columns_takes_the_rows_of_the_read_expression() {
        let plan = plan_meta(20, 4, 400, 3);
        assert_eq!(plan.summary, 4);
        assert_eq!(plan.list, 14, "the list takes each row after the summary");
        assert!(!plan.reads_as);
    }

    #[test]
    fn a_panel_of_no_rows_plans_no_row() {
        let plan = plan_meta(0, 8, 4, 3);
        assert_eq!(plan.summary, 0);
        assert_eq!(plan.list, 0);
        assert!(!plan.reads_as);
    }

    #[test]
    fn a_count_above_the_height_of_a_screen_stays_inside_a_u16() {
        assert_eq!(as_rows(12), 12);
        assert_eq!(as_rows(usize::MAX), u16::MAX);
    }

    #[test]
    fn narrow_meta_and_stats_panels_never_overwrite_right_border() {
        let dir = std::env::temp_dir().join("peruse-narrow-panels");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let csv = dir.join("s.csv");
        std::fs::write(&csv, "long_column_name\nalpha\nalpha\nbeta\n").unwrap();
        let engine = peruse_core::Engine::open(
            csv.to_str().unwrap(),
            &peruse_core::OpenOptions::default(),
        )
        .unwrap();
        let meta = engine.file_meta().unwrap();
        let schema = engine.describe(&peruse_core::View::default()).unwrap();
        let stats = engine
            .column_stats(&peruse_core::View::default(), &schema.columns[0], 5)
            .unwrap();
        let (worker, opened) = peruse_core::Worker::spawn(
            csv.to_str().unwrap(),
            peruse_core::OpenOptions::default(),
        )
        .unwrap();
        let mut app = App::new(
            worker,
            opened,
            peruse_core::theme::builtin("peruse-dark").unwrap(),
            false,
        );
        app.schema = schema;
        app.meta = Some(meta);
        app.on_response(peruse_core::Response::Stats {
            epoch: app.epoch(),
            stats: Box::new(stats),
        });
        let p = Paint::new(crate::colors::Depth::True);

        // Draw into narrow widths inside a wider buffer so we can check both
        // the right border of the panel and the cell immediately outside it.
        for width in [2u16, 4, 6, 8, 12, 18] {
            let full = Rect::new(0, 0, width + 4, 20);
            let panel = Rect::new(0, 0, width, 20);
            for kind in ["meta", "stats"] {
                let mut buf = Buffer::empty(full);
                if kind == "meta" {
                    draw_meta(&mut buf, panel, &app, &p);
                } else {
                    draw_stats(&mut buf, panel, &app, &p);
                }
                let border_x = panel.right() - 1;
                for y in 1..panel.height - 1 {
                    assert_eq!(
                        buf[(border_x, y)].symbol(),
                        "│",
                        "{kind} overwrote right border at width={width}, y={y}"
                    );
                    assert_eq!(
                        buf[(border_x + 1, y)].symbol(),
                        " ",
                        "{kind} wrote past panel boundary at width={width}, y={y}"
                    );
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
