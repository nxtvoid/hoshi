//! Comma, semicolon and tab separated text: indexed once by row, and by line when its source
//! is shown, each row split into cells only when it is shown.

use encoding_rs::{Encoding, UTF_8, WINDOWS_1252};
use std::sync::OnceLock;

pub struct Delimited {
    text: String,
    separator: u8,
    /// A quoted cell may hold line breaks, so rows aren't lines.
    rows: Starts,
    lines: OnceLock<Starts>,
    columns: usize,
}

/// How many rows, or lines, one kept start covers.
const STRIDE: usize = 16;
/// How far past the last kept start a start is kept too, so no row is read through a long
/// one before it.
const SPAN: usize = 64 * 1024;

/// Where rows or lines start, kept for every [`STRIDE`]th one so a text of tiny rows needs
/// little more memory than itself; the others are read on from the nearest kept.
#[derive(Default)]
struct Starts {
    kept: Vec<usize>,
    /// Starts past a long stretch, with their entry's index.
    far: Vec<(usize, usize)>,
    count: usize,
    last: usize,
}

impl Starts {
    fn push(&mut self, start: usize) {
        if self.count.is_multiple_of(STRIDE) {
            self.kept.push(start);
            self.last = start;
        } else if start - self.last >= SPAN {
            self.far.push((self.count, start));
            self.last = start;
        }
        self.count += 1;
    }

    fn truncate(&mut self, count: usize) {
        self.count = self.count.min(count);
        self.kept.truncate(self.count.div_ceil(STRIDE));
        let far = self.far.partition_point(|(index, _)| *index < self.count);
        self.far.truncate(far);
    }

    /// Where entry `index` starts, with `end` giving where the entry starting at a byte ends.
    fn start(&self, index: usize, end: impl Fn(usize) -> usize) -> Option<usize> {
        if index >= self.count {
            return None;
        }
        let kept = (index / STRIDE * STRIDE, self.kept[index / STRIDE]);
        let far = self.far.partition_point(|(at, _)| *at <= index);
        let (from, start) = match far.checked_sub(1).map(|at| self.far[at]) {
            Some(far) if far.0 > kept.0 => far,
            _ => kept,
        };
        Some((from..index).fold(start, |start, _| end(start)))
    }
}

/// The text of a file's bytes: UTF-8, or UTF-16 with its byte order mark, or else
/// Windows-1252, as spreadsheets save CSV on Windows. UTF-8 keeps the bytes' memory.
pub fn decode(mut bytes: Vec<u8>) -> String {
    if let Some((encoding, bom)) = Encoding::for_bom(&bytes) {
        if encoding != UTF_8 {
            return encoding
                .decode_without_bom_handling(&bytes[bom..])
                .0
                .into_owned();
        }
        bytes.drain(..bom);
    }
    let bytes = match String::from_utf8(bytes) {
        Ok(text) => return text,
        Err(error) => error.into_bytes(),
    };
    let (mut multibyte, mut invalid) = (0usize, 0usize);
    for chunk in bytes.utf8_chunks() {
        multibyte += chunk
            .valid()
            .chars()
            .filter(|char| !char.is_ascii())
            .count();
        invalid += usize::from(!chunk.invalid().is_empty());
    }
    if multibyte >= invalid * 10 {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        WINDOWS_1252
            .decode_without_bom_handling(&bytes)
            .0
            .into_owned()
    }
}

/// The separator of a `.csv`: a semicolon when the first two records with a comma or a
/// semicolon use it consistently and commas don't, as files saved where the comma is the
/// decimal mark do. A title or a blank line before them doesn't count.
pub fn csv_separator(text: &str) -> u8 {
    let mut commas = [0usize; 2];
    let mut semicolons = [0usize; 2];
    let mut record = 0;
    let mut quoted = false;
    let mut field_start = true;
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if quoted {
            if byte == b'"' {
                if bytes.get(index + 1) == Some(&b'"') {
                    index += 1;
                } else {
                    quoted = false;
                }
            }
            index += 1;
            continue;
        }
        match byte {
            b'"' if field_start => quoted = true,
            b'\n' | b'\r' => {
                if byte == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
                    index += 1;
                }
                if commas[record] + semicolons[record] > 0 {
                    if record == 1 {
                        break;
                    }
                    record = 1;
                }
                field_start = true;
                index += 1;
                continue;
            }
            b',' => commas[record] += 1,
            b';' => semicolons[record] += 1,
            _ => {}
        }
        field_start = byte == b',' || byte == b';';
        index += 1;
    }
    if commas[1] + semicolons[1] == 0 {
        return if semicolons[0] > commas[0] {
            b';'
        } else {
            b','
        };
    }
    let consistent = |counts: [usize; 2]| counts[0] > 0 && counts[1] == counts[0];
    if consistent(semicolons) && !consistent(commas) {
        b';'
    } else {
        b','
    }
}

impl Delimited {
    pub fn new(mut text: String, separator: u8) -> Self {
        if text.starts_with('\u{feff}') {
            text.drain(..'\u{feff}'.len_utf8());
        }
        let (rows, columns) = index_rows(text.as_bytes(), separator);
        Self {
            text,
            separator,
            rows,
            lines: OnceLock::new(),
            columns,
        }
    }

    pub fn separator(&self) -> char {
        char::from(self.separator)
    }

    pub fn rows(&self) -> usize {
        self.rows.count
    }

    pub fn columns(&self) -> usize {
        self.columns
    }

    #[cfg(test)]
    pub fn row(&self, index: usize) -> Vec<String> {
        self.row_in(index, 0..usize::MAX)
    }

    /// The cells of row `index` in `columns`, the first of them first; the row may have fewer.
    pub fn row_in(&self, index: usize, columns: std::ops::Range<usize>) -> Vec<String> {
        let bytes = self.text.as_bytes();
        let end = |start| row_end(bytes, start, self.separator).0;
        let Some(start) = self.rows.start(index, end) else {
            return Vec::new();
        };
        split(
            without_break(&self.text[start..end(start)]),
            self.separator,
            columns,
        )
    }

    fn line_starts(&self) -> &Starts {
        self.lines.get_or_init(|| index_lines(self.text.as_bytes()))
    }

    pub fn lines_indexed(&self) -> bool {
        self.lines.get().is_some()
    }

    pub fn lines(&self) -> usize {
        self.line_starts().count
    }

    pub fn line(&self, index: usize) -> &str {
        let bytes = self.text.as_bytes();
        let end = |start| line_end(bytes, start);
        let Some(start) = self.line_starts().start(index, end) else {
            return "";
        };
        without_break(&self.text[start..end(start)])
    }
}

fn without_break(row: &str) -> &str {
    row.strip_suffix("\r\n")
        .or_else(|| row.strip_suffix('\n'))
        .or_else(|| row.strip_suffix('\r'))
        .unwrap_or(row)
}

/// Where the row starting at `start` ends, past its line break, and how many cells it has.
fn row_end(bytes: &[u8], start: usize, separator: u8) -> (usize, usize) {
    let mut quoted = false;
    let mut field_start = true;
    let mut cells = 1;
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        if quoted {
            if byte == b'"' {
                if bytes.get(index + 1) == Some(&b'"') {
                    index += 1;
                } else {
                    quoted = false;
                }
            }
            index += 1;
            continue;
        }
        if byte == b'"' && field_start {
            quoted = true;
            field_start = false;
        } else if byte == separator {
            cells += 1;
            field_start = true;
        } else if byte == b'\n' || byte == b'\r' {
            return (break_end(bytes, index), cells);
        } else {
            field_start = false;
        }
        index += 1;
    }
    (bytes.len(), cells)
}

/// Past the line break at `index`, `\r\n` counting as one.
fn break_end(bytes: &[u8], index: usize) -> usize {
    if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
        index + 2
    } else {
        index + 1
    }
}

fn line_end(bytes: &[u8], start: usize) -> usize {
    bytes[start..]
        .iter()
        .position(|byte| matches!(byte, b'\n' | b'\r'))
        .map_or(bytes.len(), |at| break_end(bytes, start + at))
}

/// Where the rows start, blank lines after the last one left out, and how many cells the
/// widest row has.
fn index_rows(bytes: &[u8], separator: u8) -> (Starts, usize) {
    let mut rows = Starts::default();
    let (mut filled, mut widest) = (0, 0);
    let mut start = 0;
    while start < bytes.len() {
        let (end, cells) = row_end(bytes, start, separator);
        rows.push(start);
        if !bytes[start..end]
            .iter()
            .all(|byte| matches!(byte, b'\n' | b'\r'))
        {
            filled = rows.count;
        }
        widest = widest.max(cells);
        start = end;
    }
    rows.truncate(filled);
    (rows, widest)
}

fn index_lines(bytes: &[u8]) -> Starts {
    let mut lines = Starts::default();
    let mut start = 0;
    while start < bytes.len() {
        lines.push(start);
        start = line_end(bytes, start);
    }
    lines
}

/// The cells of one row in `columns`: a cell that starts with a quote runs to its closing
/// quote, with `""` for a quote inside it. Cells outside `columns` are never built.
fn split(row: &str, separator: u8, columns: std::ops::Range<usize>) -> Vec<String> {
    let separator = char::from(separator);
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut column = 0;
    let mut quoted = false;
    let mut field_start = true;
    let mut chars = row.chars().peekable();
    while let Some(char) = chars.next() {
        if column >= columns.end {
            return cells;
        }
        let kept = column >= columns.start;
        if quoted {
            if char == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    if kept {
                        cell.push('"');
                    }
                } else {
                    quoted = false;
                }
            } else if kept {
                cell.push(char);
            }
            continue;
        }
        if char == '"' && field_start {
            quoted = true;
            field_start = false;
        } else if char == separator {
            if kept {
                cells.push(std::mem::take(&mut cell));
            }
            column += 1;
            field_start = true;
        } else {
            if kept {
                cell.push(char);
            }
            field_start = false;
        }
    }
    if columns.contains(&column) {
        cells.push(cell);
    }
    cells
}

#[cfg(test)]
mod tests {
    use super::{Delimited, csv_separator, decode};

    fn rows(table: &Delimited) -> Vec<Vec<String>> {
        (0..table.rows()).map(|index| table.row(index)).collect()
    }

    #[test]
    fn a_row_is_split_only_in_the_columns_asked() {
        let table = Delimited::new("a,\"b,\"\"c\",d,e\n".into(), b',');

        assert_eq!(table.row_in(0, 1..3), ["b,\"c", "d"]);
        assert_eq!(table.row_in(0, 3..10), ["e"]);
        assert!(table.row_in(0, 4..10).is_empty());
        assert!(table.row_in(0, 2..2).is_empty());
        assert_eq!(table.row_in(0, 0..1), ["a"]);
    }

    #[test]
    fn quoted_cells_keep_their_separators_quotes_and_line_breaks() {
        let table = Delimited::new(
            "name,notes\r\n\"Shop, Inc.\",\"said \"\"hi\"\"\nthen left\"\r\nplain,\r\n".into(),
            b',',
        );
        assert_eq!(
            rows(&table),
            [
                vec!["name", "notes"],
                vec!["Shop, Inc.", "said \"hi\"\nthen left"],
                vec!["plain", ""],
            ]
        );
        assert_eq!(table.columns(), 2);
        assert_eq!(table.lines(), 4);
        assert_eq!(table.line(2), "then left\"");
    }

    #[test]
    fn the_widest_row_sets_the_columns_and_a_last_row_may_lack_its_break() {
        let table = Delimited::new("a\tb\n1\t2\t3\n4".into(), b'\t');
        assert_eq!(table.columns(), 3);
        assert_eq!(table.rows(), 3);
        assert_eq!(table.row(2), ["4"]);
        assert!(table.row(3).is_empty());
    }

    #[test]
    fn old_mac_line_breaks_end_rows_too() {
        let table = Delimited::new("a,b\r1,2\r3,4".into(), b',');
        assert_eq!(table.rows(), 3);
        assert_eq!(table.row(1), ["1", "2"]);
        assert_eq!(table.lines(), 3);
        assert_eq!(table.line(2), "3,4");
    }

    #[test]
    fn blank_lines_at_the_end_are_not_rows_but_those_between_rows_are() {
        let table = Delimited::new("a,b\n\n1,2\n\n\r\n".into(), b',');
        assert_eq!(table.rows(), 3);
        assert_eq!(table.row(1), [""]);
        assert_eq!(table.row(2), ["1", "2"]);
    }

    #[test]
    fn a_quote_inside_an_unquoted_cell_is_text() {
        let table = Delimited::new("5\" screen,ok".into(), b',');
        assert_eq!(table.row(0), ["5\" screen", "ok"]);
    }

    #[test]
    fn the_rows_after_a_long_one_are_not_read_through_it() {
        let long = "y".repeat(200 * 1024);
        let text = format!("{}{long}\n{}", "x\n".repeat(16), "z\n".repeat(20));
        let table = Delimited::new(text, b',');

        assert_eq!(table.rows.far, [(17, 32 + long.len() + 1)]);
        assert_eq!(table.row(16), [long]);
        for row in 17..37 {
            assert_eq!(table.row(row), ["z"]);
        }
        assert!(table.row(37).is_empty());
    }

    #[test]
    fn a_text_of_tiny_rows_keeps_few_of_their_starts() {
        let table = Delimited::new("x\n".repeat(100_000), b',');

        assert_eq!((table.rows(), table.lines()), (100_000, 100_000));
        assert!(table.rows.kept.len() <= 100_000 / 16 + 1);
        assert_eq!(table.row(99_999), ["x"]);
        assert_eq!(table.line(54_321), "x");
        assert!(table.row(100_000).is_empty());
    }

    #[test]
    fn any_row_or_line_reads_as_reading_them_all_in_order() {
        let text: String = (0..50)
            .map(|row| format!("{row},\"a\nb{row}\"\r\n"))
            .chain(["\n\n".to_owned()])
            .collect();
        let table = Delimited::new(text, b',');

        assert_eq!(table.rows(), 50);
        assert_eq!(table.lines(), 102);
        for row in [0, 15, 16, 17, 33, 49] {
            assert_eq!(table.row(row), [row.to_string(), format!("a\nb{row}")]);
        }
        assert_eq!(table.line(33), "b16\"");
        assert_eq!(table.line(100), "");
    }

    #[test]
    fn an_empty_file_has_no_rows() {
        let table = Delimited::new(String::new(), b',');
        assert_eq!((table.rows(), table.columns(), table.lines()), (0, 0, 0));
    }

    #[test]
    fn the_byte_order_mark_is_not_part_of_the_first_cell() {
        let table = Delimited::new("\u{feff}id,name".into(), b',');
        assert_eq!(table.row(0), ["id", "name"]);
    }

    #[test]
    fn semicolons_win_only_when_they_are_consistent_and_commas_are_not() {
        assert_eq!(csv_separator("date;total\n2026-01-04;1,5\n"), b';');
        assert_eq!(csv_separator("a;b;c\n"), b';');
        assert_eq!(csv_separator("a,b\n1,2\n"), b',');
        assert_eq!(csv_separator("\"x;y\",z\n1,2\n"), b',');
        assert_eq!(csv_separator("a,b;c\nd,e;f\n"), b',');
        assert_eq!(csv_separator(""), b',');
        assert_eq!(csv_separator("name,address;amount\nExample;12\n"), b';');
        assert_eq!(csv_separator("a,b,c\nd,e\n"), b',');
        assert_eq!(
            csv_separator("Account statement\nDate;Description;Amount\n04/01/2026;Coffee;-3,50\n"),
            b';'
        );
        assert_eq!(csv_separator("\na;b\n1;2\n"), b';');
        assert_eq!(csv_separator("a;b;c\n\n"), b';');
    }

    #[test]
    fn text_is_read_as_utf8_utf16_or_windows_1252() {
        assert_eq!(decode("región".into()), "región");
        assert_eq!(decode(b"regi\xf3n".to_vec()), "región");
        let mostly = "año, región, café\n".repeat(4) + "\u{a0}";
        let mut stray = mostly.into_bytes();
        stray.insert(4, 0xA0);
        let read = decode(stray);
        assert!(read.starts_with("año\u{fffd}"), "{read}");
        assert!(read.ends_with("café\n\u{a0}"), "{read}");
        assert_eq!(decode(b"\xff\xfeo\0k\0".to_vec()), "ok");
        assert_eq!(decode(b"\xef\xbb\xbfid".to_vec()), "id");
    }
}
