//! The subset of rich which the command line of python prints with: text
//! wrapped at the width of the console (`Console.print` of a string) and the
//! tables of `simrun.cli._table` (`box.SIMPLE_HEAD` without edges, a padding of
//! one cell to the right of every column but the last), with the widths, the
//! wrapping and the justification of rich, so a command prints the bytes the
//! python one prints. Styles are bold markup, the bold header and the italic
//! title, written only to a terminal.

use unicode_width::UnicodeWidthChar;

/// The cells a text takes on a terminal.
pub fn cell_len(text: &str) -> usize {
    text.chars().map(char_cells).sum()
}

fn char_cells(c: char) -> usize {
    if c.is_control() {
        0
    } else {
        c.width().unwrap_or(0)
    }
}

/// Split a text into pieces of at most `width` cells, `chop_cells`.
fn chop_cells(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut total = 0;
    for c in text.chars() {
        let size = char_cells(c);
        if total + size > width {
            lines.push(c.to_string());
            total = size;
        } else {
            lines.last_mut().expect("a line").push(c);
            total += size;
        }
    }
    lines
}

/// The words of a text with the whitespace around them, `rich._wrap.words`:
/// the byte offset of the start of each and the word.
fn words(text: &str) -> Vec<(usize, &str)> {
    let mut found = Vec::new();
    let bytes: Vec<(usize, char)> = text.char_indices().collect();
    let mut i = 0;
    while i < bytes.len() {
        let start = bytes[i].0;
        while i < bytes.len() && bytes[i].1.is_whitespace() {
            i += 1;
        }
        if i == bytes.len() {
            break; // whitespace alone is no word
        }
        while i < bytes.len() && !bytes[i].1.is_whitespace() {
            i += 1;
        }
        while i < bytes.len() && bytes[i].1.is_whitespace() {
            i += 1;
        }
        let end = bytes.get(i).map_or(text.len(), |b| b.0);
        found.push((start, &text[start..end]));
    }
    found
}

/// The offsets a line is broken at to fit `width`, `rich._wrap.divide_line`.
fn divide_line(text: &str, width: usize, fold: bool) -> Vec<usize> {
    let mut breaks = Vec::new();
    let mut offset = 0;
    for (start, word) in words(text) {
        let length = cell_len(word.trim_end());
        let remaining = width.saturating_sub(offset);
        if width >= offset && remaining >= length {
            offset += cell_len(word);
        } else if length > width {
            if fold {
                let folded = chop_cells(word, width);
                let mut start = start;
                let count = folded.len();
                for (i, piece) in folded.iter().enumerate() {
                    if start > 0 {
                        breaks.push(start);
                    }
                    if i + 1 == count {
                        offset = cell_len(piece);
                    } else {
                        start += piece.len();
                    }
                }
            } else {
                if start > 0 {
                    breaks.push(start);
                }
                offset = cell_len(word);
            }
        } else if offset > 0 && start > 0 {
            breaks.push(start);
            offset = cell_len(word);
        }
    }
    breaks
}

/// The text cut to `width` cells or padded to them, `set_cell_size`.
fn set_cell_size(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut total = 0;
    for c in text.chars() {
        let size = char_cells(c);
        if total + size > width {
            break;
        }
        out.push(c);
        total += size;
    }
    out.push_str(&" ".repeat(width - total));
    out
}

/// How a column wraps and aligns its values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A value too long for its column wraps (`overflow="fold"`).
    Fold,
    /// A value never wraps (`_whole`: `no_wrap`, `overflow="ignore"`).
    Whole,
    /// Right-aligned, never wrapped (`_number`).
    Number,
}

/// Justification of a line, `Lines.justify`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Justify {
    /// None: the lines as wrapped.
    Default,
    /// Padded to the width.
    Left,
    /// Centered, padded on both sides.
    Center,
    /// Right-aligned.
    Right,
}

/// Overflow of a line which is longer than its width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overflow {
    /// Folded onto the next lines.
    Fold,
    /// Cut, with an ellipsis.
    Ellipsis,
    /// Kept, cut by the cell later.
    Ignore,
}

fn rstrip_end(line: &mut String, width: usize) {
    let length = line.chars().count();
    if length > width {
        let excess = length - width;
        let trimmed = line.trim_end_matches(char::is_whitespace);
        let whitespace = line[trimmed.len()..].chars().count();
        let cut = whitespace.min(excess);
        let keep = length - cut;
        *line = line.chars().take(keep).collect();
    }
}

fn truncate(line: &mut String, width: usize, overflow: Overflow, pad: bool) {
    let mut length = 0;
    if overflow != Overflow::Ignore {
        length = cell_len(line);
        if length > width {
            *line = match overflow {
                Overflow::Ellipsis => format!("{}…", set_cell_size(line, width.saturating_sub(1))),
                _ => set_cell_size(line, width),
            };
        }
    }
    if pad && length < width {
        line.push_str(&" ".repeat(width - length));
    }
}

/// Wrap a text to `width` cells as `Text.wrap` of rich does.
pub fn wrap(
    text: &str,
    width: usize,
    justify: Justify,
    overflow: Overflow,
    no_wrap: bool,
) -> Vec<String> {
    let no_wrap = no_wrap || overflow == Overflow::Ignore;
    let mut lines = Vec::new();
    for raw in text.split('\n') {
        let line = raw.replace('\t', "        ");
        let mut pieces: Vec<String> = if no_wrap {
            if overflow == Overflow::Ignore {
                lines.push(line);
                continue;
            }
            vec![line]
        } else {
            let offsets = divide_line(&line, width, overflow == Overflow::Fold);
            let mut pieces = Vec::new();
            let mut last = 0;
            for offset in offsets.into_iter().chain([line.len()]) {
                pieces.push(line[last..offset].to_owned());
                last = offset;
            }
            for piece in &mut pieces {
                rstrip_end(piece, width);
            }
            pieces
        };
        for piece in &mut pieces {
            match justify {
                Justify::Default => {}
                Justify::Left => truncate(piece, width, overflow, true),
                Justify::Center => {
                    let trimmed = piece.trim_end().to_owned();
                    *piece = trimmed;
                    truncate(piece, width, overflow, false);
                    let left = width.saturating_sub(cell_len(piece)) / 2;
                    *piece = format!("{}{piece}", " ".repeat(left));
                    let right = width.saturating_sub(cell_len(piece));
                    piece.push_str(&" ".repeat(right));
                }
                Justify::Right => {
                    let trimmed = piece.trim_end().to_owned();
                    *piece = trimmed;
                    truncate(piece, width, overflow, false);
                    let left = width.saturating_sub(cell_len(piece));
                    *piece = format!("{}{piece}", " ".repeat(left));
                }
            }
            truncate(piece, width, overflow, false);
        }
        lines.extend(pieces);
    }
    lines
}

/// The output of a command: the width of the console and whether it styles.
#[derive(Debug, Clone, Copy)]
pub struct Console {
    /// The width in cells.
    pub width: usize,
    /// Whether bold and italic are written (a terminal).
    pub styled: bool,
}

const BOLD: &str = "\x1b[1m";
const ITALIC: &str = "\x1b[3m";
const RESET: &str = "\x1b[0m";

impl Console {
    /// The console of the standard output, as rich finds it: the size of the
    /// first terminal of standard input, output and error, `COLUMNS` instead
    /// when it is a number, else 80; styled on a terminal or with `FORCE_COLOR`,
    /// never with `TERM=dumb`.
    pub fn stdout() -> Self {
        use std::io::IsTerminal;
        let dumb = std::env::var("TERM").is_ok_and(|t| t == "dumb" || t == "unknown");
        let mut width = if dumb {
            None
        } else {
            [
                terminal_size::terminal_size_of(std::io::stdin()),
                terminal_size::terminal_size_of(std::io::stdout()),
                terminal_size::terminal_size_of(std::io::stderr()),
            ]
            .into_iter()
            .flatten()
            .next()
            .map(|(w, _)| usize::from(w.0))
        };
        if let Ok(columns) = std::env::var("COLUMNS")
            && !columns.is_empty()
            && columns.chars().all(|c| c.is_ascii_digit())
        {
            width = columns.parse().ok();
        }
        let forced = std::env::var("FORCE_COLOR").is_ok_and(|v| !v.is_empty());
        Self {
            width: width.filter(|w| *w > 0).unwrap_or(80),
            styled: !dumb && (forced || std::io::stdout().is_terminal()),
        }
    }

    /// A console of a width which does not style, for the tests and goldens.
    pub fn plain(width: usize) -> Self {
        Self {
            width,
            styled: false,
        }
    }

    /// A text as `Console.print` writes it, with the markup `[bold]...[/bold]`:
    /// wrapped at the width, every line ended.
    pub fn text(&self, markup: &str) -> String {
        let plain = markup.replace("[bold]", "").replace("[/bold]", "");
        let lines = wrap(&plain, self.width, Justify::Default, Overflow::Fold, false);
        let mut out = String::new();
        // the bold spans of the markup, by their offsets in the plain text
        let spans = bold_spans(markup);
        let mut offset = 0;
        for line in lines {
            if self.styled && !spans.is_empty() {
                out.push_str(&styled_line(&line, offset, &spans));
            } else {
                out.push_str(&line);
            }
            offset += line.len();
            // the break between lines consumed no character of the text but a newline
            if plain[offset.min(plain.len())..].starts_with('\n') {
                offset += 1;
            }
            out.push('\n');
        }
        out
    }

    fn bold(&self, text: &str) -> String {
        if self.styled {
            format!("{BOLD}{text}{RESET}")
        } else {
            text.to_owned()
        }
    }

    fn italic(&self, text: &str) -> String {
        if self.styled {
            format!("{ITALIC}{text}{RESET}")
        } else {
            text.to_owned()
        }
    }
}

fn bold_spans(markup: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut plain = 0;
    let mut rest = markup;
    let mut open = None;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("[bold]") {
            open = Some(plain);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("[/bold]") {
            if let Some(start) = open.take() {
                spans.push((start, plain));
            }
            rest = after;
        } else {
            let c = rest.chars().next().expect("not empty");
            plain += c.len_utf8();
            rest = &rest[c.len_utf8()..];
        }
    }
    spans
}

fn styled_line(line: &str, offset: usize, spans: &[(usize, usize)]) -> String {
    let mut out = String::new();
    for (i, c) in line.char_indices() {
        let at = offset + i;
        if spans.iter().any(|(s, _)| *s == at) {
            out.push_str(BOLD);
        }
        if spans.iter().any(|(_, e)| *e == at) {
            out.push_str(RESET);
        }
        out.push(c);
    }
    if spans
        .iter()
        .any(|(s, e)| *s < offset + line.len() && *e >= offset + line.len())
    {
        out.push_str(RESET);
    }
    out
}

/// A column of a table.
#[derive(Debug, Clone)]
pub struct Column {
    /// The header.
    pub header: String,
    /// How it wraps and aligns.
    pub kind: Kind,
}

impl Column {
    /// A column whose values wrap.
    pub fn fold(header: &str) -> Self {
        Self {
            header: header.to_owned(),
            kind: Kind::Fold,
        }
    }
    /// A column whose values never wrap, `_whole`.
    pub fn whole(header: &str) -> Self {
        Self {
            header: header.to_owned(),
            kind: Kind::Whole,
        }
    }
    /// A column of numbers, `_number`.
    pub fn number(header: &str) -> Self {
        Self {
            header: header.to_owned(),
            kind: Kind::Number,
        }
    }

    fn render(self_kind: Kind, text: &str, width: usize) -> Vec<String> {
        match self_kind {
            Kind::Fold => wrap(text, width, Justify::Left, Overflow::Fold, false),
            Kind::Whole => wrap(text, width, Justify::Left, Overflow::Ignore, true),
            Kind::Number => wrap(text, width, Justify::Right, Overflow::Ellipsis, true),
        }
    }
}

/// A table of the command line, `simrun.cli._table`.
#[derive(Debug, Clone, Default)]
pub struct Table {
    /// The columns.
    pub columns: Vec<Column>,
    /// The rows, a value per column.
    pub rows: Vec<Vec<String>>,
    /// The title above the table, centered.
    pub title: Option<String>,
}

/// `(minimum, maximum)` of a text, `Text.__rich_measure__`.
fn measure(text: &str) -> (usize, usize) {
    let maximum = text.lines().map(cell_len).max().unwrap_or(0);
    let minimum = text
        .split_whitespace()
        .map(cell_len)
        .max()
        .unwrap_or(maximum);
    (minimum, maximum)
}

/// `ratio_reduce` of rich.
fn ratio_reduce(
    total: usize,
    ratios: &[usize],
    maximums: &[usize],
    values: &[usize],
) -> Vec<usize> {
    let ratios: Vec<usize> = ratios
        .iter()
        .zip(maximums)
        .map(|(r, m)| if *m > 0 { *r } else { 0 })
        .collect();
    let mut total_ratio: usize = ratios.iter().sum();
    if total_ratio == 0 {
        return values.to_vec();
    }
    let mut remaining = total as f64;
    let mut result = Vec::new();
    for ((ratio, maximum), value) in ratios.iter().zip(maximums).zip(values) {
        if *ratio > 0 && total_ratio > 0 {
            let share = (*ratio as f64 * remaining / total_ratio as f64).round_ties_even();
            let distributed = (*maximum as f64).min(share) as usize;
            result.push(value.saturating_sub(distributed));
            remaining -= distributed as f64;
            total_ratio -= ratio;
        } else {
            result.push(*value);
        }
    }
    result
}

/// `Table._collapse_widths` of rich.
fn collapse(widths: &[usize], wrapable: &[bool], max_width: usize) -> Vec<usize> {
    let mut widths = widths.to_vec();
    let mut total: usize = widths.iter().sum();
    if !wrapable.iter().any(|w| *w) {
        return widths;
    }
    while total > 0 && total > max_width {
        let excess = total - max_width;
        let max_column = widths
            .iter()
            .zip(wrapable)
            .filter(|(_, w)| **w)
            .map(|(v, _)| *v)
            .max()
            .unwrap_or(0);
        let second = widths
            .iter()
            .zip(wrapable)
            .map(|(v, w)| if *w && *v != max_column { *v } else { 0 })
            .max()
            .unwrap_or(0);
        let difference = max_column - second;
        let ratios: Vec<usize> = widths
            .iter()
            .zip(wrapable)
            .map(|(v, w)| usize::from(*v == max_column && *w))
            .collect();
        if !ratios.iter().any(|r| *r > 0) || difference == 0 {
            break;
        }
        let maximums = vec![excess.min(difference); widths.len()];
        widths = ratio_reduce(excess, &ratios, &maximums, &widths);
        total = widths.iter().sum();
    }
    widths
}

impl Table {
    /// A table of these columns.
    pub fn new(columns: Vec<Column>) -> Self {
        Self {
            columns,
            rows: Vec::new(),
            title: None,
        }
    }

    /// Add a row.
    pub fn row(&mut self, values: Vec<String>) {
        self.rows.push(values);
    }

    fn padding(&self, index: usize) -> usize {
        usize::from(index + 1 < self.columns.len())
    }

    /// `Table._measure_column` at `max_width`.
    fn measure_column(&self, index: usize, max_width: usize) -> (usize, usize) {
        if max_width < 1 {
            return (0, 0);
        }
        let pad = self.padding(index);
        let cells = std::iter::once(self.columns[index].header.as_str())
            .chain(self.rows.iter().map(|r| r[index].as_str()));
        let mut minimum = 0;
        let mut maximum = 0;
        let mut any = false;
        for cell in cells {
            any = true;
            let (low, high) = if max_width < pad + 1 {
                (max_width, max_width)
            } else {
                let inner = max_width - pad;
                let (low, high) = measure(cell);
                let (low, high) = (low.min(high), high);
                let (low, high) = (low.min(inner), high.min(inner));
                let (low, high) = if high < 1 { (0, 0) } else { (low, high) };
                ((low + pad).min(max_width), (high + pad).min(max_width))
            };
            minimum = minimum.max(low);
            maximum = maximum.max(high);
        }
        if !any {
            return (1, max_width);
        }
        (minimum.min(max_width), maximum.min(max_width))
    }

    fn widths(&self, max_width: usize) -> Vec<usize> {
        let n = self.columns.len();
        let mut widths: Vec<usize> = (0..n)
            .map(|i| self.measure_column(i, max_width).1.max(1))
            .collect();
        let total: usize = widths.iter().sum();
        if total > max_width {
            let wrapable: Vec<bool> = self.columns.iter().map(|c| c.kind == Kind::Fold).collect();
            widths = collapse(&widths, &wrapable, max_width);
            let total: usize = widths.iter().sum();
            if total > max_width {
                widths = ratio_reduce(total - max_width, &vec![1; n], &widths, &widths);
            }
            widths = (0..n)
                .map(|i| self.measure_column(i, widths[i]).1)
                .collect();
        }
        widths
    }

    /// The table as `Console.print` of rich writes it at the width of `console`.
    pub fn render(&self, console: &Console) -> String {
        if self.columns.is_empty() {
            return "\n".to_owned();
        }
        let extra = self.columns.len() - 1;
        let widths = self.widths(console.width.saturating_sub(extra));
        let table_width: usize = widths.iter().sum::<usize>() + extra;
        let mut out = String::new();
        if let Some(title) = &self.title {
            for line in wrap(title, table_width, Justify::Center, Overflow::Fold, false) {
                out.push_str(&console.italic(&line));
                out.push('\n');
            }
        }
        let header: Vec<String> = self.columns.iter().map(|c| c.header.clone()).collect();
        for (index, row) in std::iter::once(&header).chain(&self.rows).enumerate() {
            let cells: Vec<Vec<String>> = row
                .iter()
                .zip(&self.columns)
                .zip(&widths)
                .enumerate()
                .map(|(i, ((value, column), width))| {
                    let pad = self.padding(i);
                    let inner = width.saturating_sub(pad);
                    // the lines of the content at its width, then the padding; a
                    // console of no width renders nothing
                    if inner == 0 {
                        return Vec::new();
                    }
                    Column::render(column.kind, value, inner)
                        .into_iter()
                        .map(|line| {
                            format!(
                                "{}{}",
                                set_cell_size(&line, inner),
                                " ".repeat(width - inner)
                            )
                        })
                        .collect()
                })
                .collect();
            let height = cells.iter().map(Vec::len).max().unwrap_or(1).max(1);
            for line in 0..height {
                let parts: Vec<String> = cells
                    .iter()
                    .zip(&widths)
                    .map(|(cell, width)| {
                        // the header aligns at the bottom, a row at the top
                        let offset = if index == 0 { height - cell.len() } else { 0 };
                        let text = line
                            .checked_sub(offset)
                            .and_then(|l| cell.get(l))
                            .cloned()
                            .unwrap_or_else(|| " ".repeat(*width));
                        if index == 0 {
                            console.bold(&text)
                        } else {
                            text
                        }
                    })
                    .collect();
                out.push_str(&parts.join(" "));
                out.push('\n');
            }
            if index == 0 {
                out.push_str(&"─".repeat(table_width));
                out.push('\n');
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_as_rich_prints_it() {
        let mut table = Table::new(vec![
            Column::whole("run"),
            Column::whole("state"),
            Column::fold("group"),
            Column::fold("by"),
            Column::whole("priority"),
        ]);
        table.row(vec![
            "20261129-101010-abcdef".into(),
            "queued".into(),
            "hctz-variants-of-the-pk-fit-and-more".into(),
            "mk-bot".into(),
            "owner".into(),
        ]);
        table.row(vec![
            "20261129-101011-abcdef".into(),
            "succeeded".into(),
            "g".into(),
            "mk".into(),
            "standard".into(),
        ]);
        assert_eq!(
            table.render(&Console::plain(80)),
            "run                     state      group                        by      priority\n────────────────────────────────────────────────────────────────────────────────\n20261129-101010-abcdef  queued     hctz-variants-of-the-pk-fit  mk-bot  owner   \n                                   -and-more                                    \n20261129-101011-abcdef  succeeded  g                            mk      standard\n"
        );
        assert_eq!(
            table.render(&Console::plain(40)),
            "run                   state      priorit\n────────────────────────────────────────\n20261129-101010-abcd  queued     owner  \n20261129-101011-abcd  succeed    standar\n"
        );
    }

    #[test]
    fn a_title_and_numbers() {
        let mut table = Table::new(vec![
            Column::fold("task"),
            Column::number("units"),
            Column::number("elapsed"),
        ]);
        table.title = Some("20261129-x: running".into());
        table.row(vec!["squares".into(), "3/10".into(), "12 s".into()]);
        assert_eq!(
            table.render(&Console::plain(80)),
            "  20261129-x: running  \ntask     units  elapsed\n───────────────────────\nsquares   3/10     12 s\n"
        );
        let empty = Table::new(vec![Column::fold("path"), Column::number("bytes")]);
        assert_eq!(
            empty.render(&Console::plain(80)),
            "path  bytes\n───────────\n"
        );
    }

    #[test]
    fn text_wraps_as_rich_wraps_it() {
        let console = Console::plain(30);
        assert_eq!(
            console.text(
                "submitted [bold]abc[/bold] (x) and a very long message that wraps around the width"
            ),
            "submitted abc (x) and a very \nlong message that wraps around\nthe width\n"
        );
    }
}
