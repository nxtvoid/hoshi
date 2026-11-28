//! Excel and OpenDocument workbooks: the names of the sheets a reader sees, and the values of
//! one sheet's cells.

use super::{Kind, MAX_CELLS, MAX_COLUMNS, MAX_SHEETS, TableFailure, Value};
use calamine::{
    Cell, Data, DataRef, Range, Reader, SheetType, SheetVisible, Sheets, open_workbook,
};
use std::fmt::Display;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

pub type Book = Sheets<BufReader<File>>;

/// The workbook at `path`, read as its extension says, whatever its case.
pub fn open(path: &Path) -> Result<Book, TableFailure> {
    let extension = super::extension(&path.to_string_lossy()).unwrap_or_default();
    Ok(match extension.as_str() {
        "xls" => Sheets::Xls(open_workbook(path).map_err(unreadable)?),
        "xlsx" | "xlsm" => Sheets::Xlsx(open_workbook(path).map_err(unreadable)?),
        "xlsb" => Sheets::Xlsb(open_workbook(path).map_err(unreadable)?),
        "ods" => Sheets::Ods(open_workbook(path).map_err(unreadable)?),
        _ => return Err(TableFailure::Read(format!("not a workbook: .{extension}"))),
    })
}

fn unreadable(error: impl Display) -> TableFailure {
    TableFailure::Read(error.to_string())
}

/// The visible worksheets of `book`, in its order; charts and macros are left out. Refused
/// past [`MAX_SHEETS`].
pub fn sheets(book: &Book) -> Result<Vec<String>, TableFailure> {
    let sheets: Vec<String> = book
        .sheets_metadata()
        .iter()
        .filter(|sheet| sheet.visible == SheetVisible::Visible && sheet.typ == SheetType::WorkSheet)
        .map(|sheet| sheet.name.clone())
        .collect();
    if sheets.len() > MAX_SHEETS {
        return Err(TableFailure::TooLarge);
    }
    Ok(sheets)
}

/// A sheet's cells that hold a value, by row and then column: only they take memory, however
/// far apart they are.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sheet {
    cells: Vec<((u32, u32), Data)>,
    columns: usize,
}

impl Sheet {
    /// The sheet of `cells`, in any order; an empty one is left out, and of a position given
    /// twice the first is kept.
    pub fn new(mut cells: Vec<((u32, u32), Data)>) -> Self {
        cells.retain(|(_, data)| *data != Data::Empty);
        cells.sort_by_key(|(position, _)| *position);
        cells.dedup_by_key(|(position, _)| *position);
        let columns = cells
            .iter()
            .map(|((_, column), _)| *column as usize + 1)
            .max()
            .unwrap_or(0);
        Self { cells, columns }
    }

    pub fn cells(&self) -> &[((u32, u32), Data)] {
        &self.cells
    }

    #[cfg(test)]
    pub fn get(&self, row: u32, column: u32) -> Option<&Data> {
        self.cells
            .binary_search_by_key(&(row, column), |(position, _)| *position)
            .ok()
            .map(|at| &self.cells[at].1)
    }

    /// The rows and columns from A1 to the last cell with a value, so they keep their numbers
    /// and letters.
    pub fn size(&self) -> (usize, usize) {
        let rows = self
            .cells
            .last()
            .map_or(0, |((row, _), _)| *row as usize + 1);
        (rows, self.columns)
    }

    /// The values of row `row` in `columns`, the first of them first.
    pub fn values(&self, row: usize, columns: std::ops::Range<usize>) -> Vec<Value> {
        let mut values = vec![Value::default(); columns.len()];
        let Ok(row) = u32::try_from(row) else {
            return values;
        };
        let first = self
            .cells
            .partition_point(|((at, column), _)| (*at, *column as usize) < (row, columns.start));
        for ((at, column), data) in &self.cells[first..] {
            let column = *column as usize;
            if *at != row || column >= columns.end {
                break;
            }
            values[column - columns.start] = Value {
                text: text(data),
                kind: kind(data),
            };
        }
        values
    }
}

impl From<&Range<Data>> for Sheet {
    fn from(range: &Range<Data>) -> Self {
        let (top, left) = range.start().unwrap_or_default();
        Self::new(
            range
                .used_cells()
                .map(|(row, column, data)| ((top + row as u32, left + column as u32), data.clone()))
                .collect(),
        )
    }
}

/// The cells of sheet `name`; refused, before they are all held, once they span more than
/// [`MAX_CELLS`] from A1.
pub fn sheet(book: &mut Book, name: &str) -> Result<Sheet, TableFailure> {
    let sheet = match book {
        Sheets::Xlsx(xlsx) => {
            let mut cells = xlsx.worksheet_cells_reader(name).map_err(unreadable)?;
            sparse(|| cells.next_cell())?
        }
        Sheets::Xlsb(xlsb) => {
            let mut cells = xlsb.worksheet_cells_reader(name).map_err(unreadable)?;
            sparse(|| cells.next_cell())?
        }
        book => Sheet::from(&book.worksheet_range(name).map_err(unreadable)?),
    };
    let (rows, columns) = sheet.size();
    if too_large(rows as u64, columns as u64) {
        return Err(TableFailure::TooLarge);
    }
    Ok(sheet)
}

pub(super) fn too_large(rows: u64, columns: u64) -> bool {
    columns > MAX_COLUMNS as u64 || rows.saturating_mul(columns) > MAX_CELLS
}

/// The cells `next` reads one by one, held only while they fit.
fn sparse<'a, E: Display>(
    mut next: impl FnMut() -> Result<Option<Cell<DataRef<'a>>>, E>,
) -> Result<Sheet, TableFailure> {
    let mut cells = Vec::new();
    let (mut rows, mut columns) = (0u64, 0u64);
    while let Some(cell) = next().map_err(unreadable)? {
        if *cell.get_value() == DataRef::Empty {
            continue;
        }
        let (row, column) = cell.get_position();
        rows = rows.max(u64::from(row) + 1);
        columns = columns.max(u64::from(column) + 1);
        if too_large(rows, columns) {
            return Err(TableFailure::TooLarge);
        }
        cells.push(((row, column), Data::from(cell.get_value().clone())));
    }
    Ok(Sheet::new(cells))
}

fn kind(data: &Data) -> Kind {
    match data {
        Data::Int(_) | Data::Float(_) | Data::DurationIso(_) => Kind::Number,
        Data::DateTime(date) if date.is_duration() => Kind::Number,
        Data::DateTime(_) | Data::DateTimeIso(_) => Kind::Date,
        Data::Bool(value) => Kind::Logical(*value),
        Data::String(_) | Data::Error(_) | Data::Empty => Kind::Text,
    }
}

/// A cell as Excel's General format shows it: whole numbers without decimals, others without
/// the float's trailing noise, dates as ISO dates. True and false have no text: the app names
/// them.
fn text(data: &Data) -> String {
    match data {
        Data::Empty | Data::Bool(_) => String::new(),
        Data::String(text) => text.clone(),
        Data::DateTimeIso(text) => iso_moment(text).unwrap_or_else(|| text.clone()),
        Data::DurationIso(text) => iso_duration(text).unwrap_or_else(|| text.clone()),
        Data::Int(number) => number.to_string(),
        Data::Float(number) => float_text(*number),
        Data::Error(error) => error.to_string(),
        Data::DateTime(date) => {
            if date.is_duration() {
                return date.as_duration().map_or_else(
                    || float_text(date.as_f64()),
                    |duration| clock(duration.num_seconds()),
                );
            }
            match date.as_datetime() {
                Some(moment) if (0.0..1.0).contains(&date.as_f64()) => {
                    moment.format("%H:%M:%S").to_string()
                }
                Some(moment) => moment_text(moment),
                None => float_text(date.as_f64()),
            }
        }
    }
}

/// `seconds` as hours, minutes and seconds, with one sign.
fn clock(seconds: i64) -> String {
    let sign = if seconds < 0 { "-" } else { "" };
    let seconds = seconds.unsigned_abs();
    format!(
        "{sign}{}:{:02}:{:02}",
        seconds / 3600,
        seconds % 3600 / 60,
        seconds % 60
    )
}

/// A date, with its time when it isn't midnight.
fn moment_text(moment: chrono::NaiveDateTime) -> String {
    if moment.time() == chrono::NaiveTime::MIN {
        moment.format("%Y-%m-%d").to_string()
    } else {
        moment.format("%Y-%m-%d %H:%M:%S").to_string()
    }
}

/// An ISO date and time, as `2026-01-04T10:30:00`, written as other workbooks' dates are.
fn iso_moment(text: &str) -> Option<String> {
    chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
        .ok()
        .map(moment_text)
}

/// An ISO duration, as `PT10H30M00S`, in hours, minutes and seconds.
fn iso_duration(text: &str) -> Option<String> {
    let (negative, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let text = text.strip_prefix('P')?;
    let (days, time) = text.split_once('T').unwrap_or((text, ""));
    let mut seconds = 0f64;
    let mut add = |mut part: &str, units: &[(char, f64)]| -> Option<()> {
        while !part.is_empty() {
            let at = part.find(|char: char| char.is_ascii_alphabetic())?;
            let number: f64 = part[..at].parse().ok()?;
            let unit = part[at..].chars().next()?;
            let (_, scale) = units.iter().find(|(name, _)| *name == unit)?;
            seconds += number * scale;
            part = &part[at + 1..];
        }
        Some(())
    };
    add(days, &[('W', 604_800.), ('D', 86_400.)])?;
    add(time, &[('H', 3_600.), ('M', 60.), ('S', 1.)])?;
    if !seconds.is_finite() {
        return None;
    }
    let seconds = seconds as i64;
    Some(clock(if negative { -seconds } else { seconds }))
}

/// A number with the fifteen significant digits a spreadsheet keeps, in scientific notation
/// when it is very small or very large, as `1E-11`.
fn float_text(number: f64) -> String {
    if number == 0.0 || !number.is_finite() {
        return number.to_string();
    }
    if number.fract() == 0.0 && number.abs() < 1e15 {
        return format!("{number:.0}");
    }
    let trimmed = |text: &str| -> String {
        if text.contains('.') {
            text.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            text.to_owned()
        }
    };
    let magnitude = number.abs().log10().floor() as i32;
    if !(-5..15).contains(&magnitude) {
        let text = format!("{number:.14e}");
        let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
        let sign = if exponent.starts_with('-') { "" } else { "+" };
        return format!("{}E{sign}{exponent}", trimmed(mantissa));
    }
    let decimals = (14 - magnitude).max(0) as usize;
    trimmed(&format!("{number:.decimals$}"))
}

#[cfg(test)]
mod tests {
    use super::{Sheet, float_text, kind, text, too_large};
    use crate::table::Kind;
    use crate::table::Value;
    use calamine::{Data, ExcelDateTime, ExcelDateTimeType};

    #[test]
    fn numbers_read_as_a_spreadsheet_shows_them() {
        assert_eq!(float_text(12.0), "12");
        assert_eq!(float_text(0.1 + 0.2), "0.3");
        assert_eq!(float_text(-1.25), "-1.25");
        assert_eq!(float_text(1e-11), "1E-11");
        assert_eq!(float_text(-2.5e-7), "-2.5E-7");
        assert_eq!(float_text(0.000123), "0.000123");
        assert_eq!(float_text(1234.5678), "1234.5678");
        assert_eq!(float_text(1e20), "1E+20");
        assert_eq!(text(&Data::Int(7)), "7");
        assert_eq!(text(&Data::Empty), "");
    }

    #[test]
    fn a_cell_keeps_what_kind_of_value_it_holds() {
        assert_eq!(kind(&Data::Float(1.5)), Kind::Number);
        assert_eq!(kind(&Data::Bool(false)), Kind::Logical(false));
        assert_eq!(text(&Data::Bool(true)), "");
        assert_eq!(kind(&Data::DateTimeIso("2026-01-04".into())), Kind::Date);
        assert_eq!(kind(&Data::String("12".into())), Kind::Text);
    }

    #[test]
    fn a_sheet_reaching_the_last_cell_is_too_large() {
        assert!(too_large(1_048_576, 16_384));
        assert!(!too_large(100_000, 50));
        assert!(too_large(1, 16_385));
        assert!(!too_large(1, 16_384));
    }

    #[test]
    fn a_duration_reads_as_hours_minutes_and_seconds_with_one_sign() {
        let duration = |days| {
            Data::DateTime(ExcelDateTime::new(
                days,
                ExcelDateTimeType::TimeDelta,
                false,
            ))
        };
        assert_eq!(text(&duration(0.0625)), "1:30:00");
        assert_eq!(text(&duration(-0.0625)), "-1:30:00");
        assert_eq!(text(&duration(-0.0001)), "-0:00:08");
    }

    #[test]
    fn a_time_without_a_day_reads_as_its_time() {
        let moment =
            |days| Data::DateTime(ExcelDateTime::new(days, ExcelDateTimeType::DateTime, false));
        assert_eq!(text(&moment(0.4375)), "10:30:00");
        assert_eq!(text(&moment(46_026.437_5)), "2026-01-04 10:30:00");
        assert_eq!(text(&moment(46_026.)), "2026-01-04");
    }

    #[test]
    fn opendocument_times_and_dates_read_as_other_workbooks_do() {
        let duration = |iso: &str| text(&Data::DurationIso(iso.into()));
        assert_eq!(duration("PT10H30M00S"), "10:30:00");
        assert_eq!(duration("-PT1H30M"), "-1:30:00");
        assert_eq!(duration("P1DT2H0.5S"), "26:00:00");
        assert_eq!(duration("PT1X"), "PT1X");
        let moment = |iso: &str| text(&Data::DateTimeIso(iso.into()));
        assert_eq!(moment("2026-01-04T10:30:00"), "2026-01-04 10:30:00");
        assert_eq!(moment("2026-01-04T00:00:00"), "2026-01-04");
        assert_eq!(moment("2026-01-04"), "2026-01-04");
    }

    #[test]
    fn a_sheet_holds_only_its_cells_with_a_value() {
        let sheet = Sheet::new(vec![
            ((1219, 16_383), Data::Int(2)),
            ((0, 0), Data::Int(1)),
            ((0, 5), Data::Empty),
        ]);
        assert_eq!(sheet.size(), (1220, 16_384));
        assert_eq!(sheet.cells().len(), 2);
        assert_eq!(sheet.get(1219, 16_383), Some(&Data::Int(2)));
        let one = Value {
            text: "1".into(),
            kind: Kind::Number,
        };
        assert_eq!(sheet.values(0, 0..2), [one, Value::default()]);
        assert_eq!(sheet.values(1219, 16_382..16_384)[1].text, "2");
        assert!(
            sheet
                .values(5, 0..3)
                .iter()
                .all(|value| value.text.is_empty())
        );
    }
}
