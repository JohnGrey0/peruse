//! The read layer of Peruse. It uses the embedded database DuckDB.
//!
//! Each function in this module blocks the thread that calls it. The module
//! [`crate::worker`] calls these functions on a background thread. The user
//! interface thread therefore does not block.
//!
//! The engine never opens a data file for write access. It reads the data only
//! through the table functions `read_parquet` and `read_csv`, which can read
//! but cannot write. The engine keeps its catalog in memory.
//!
//! A database file is the one source that DuckDB itself opens. The engine
//! attaches it with the flag `READ_ONLY`, so the storage engine refuses each
//! write to the file. The promise is therefore stronger there than for a data
//! file: the database enforces it, and not the guard over the words of a
//! statement.
//!
//! This module uses the term "sniffer" for the part of DuckDB that examines a
//! CSV file and finds the delimiter, the quote character and the column types.

use anyhow::{bail, Context, Result};
use duckdb::types::Value;
use duckdb::{Connection, InterruptHandle};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use crate::ddl::{ColumnProfile, TableProfile};
use crate::meta::{ColumnFooterStats, CsvMeta, FileEntry, FileMeta, ParquetMeta};
use crate::model::{CellKind, Column, RowPage, Schema};
use crate::query::{quote_ident, quote_str, Base, View, ORDER_COLUMN, ORDER_VIEW};
use crate::source::{self, Format, Source};
use crate::stats::{CellKindWrapper, ColumnStats, Histogram};

/// The name of the table in memory that holds an indexed CSV file. The
/// function [`Engine::materialize`] makes this table.
const MAT_TABLE: &str = "__peruse_indexed";

/// The name of the table in memory that holds the position of each row of one
/// sorted view, in the order of the view. Refer to [`Engine::sorted_window`].
const SORT_TABLE: &str = "__peruse_sorted";

/// A sorted request that ends after this row reads the view through
/// [`SORT_TABLE`].
///
/// A sorted window deep in the view costs a sort of each column of each row:
/// 550 rows at row 5,000,000 of 10 million rows of Parquet cost 1.2 s, and
/// each later window costs the same. The table sorts the sort columns and the
/// position only, one time, in 0.2 s, and each window from it costs 20 ms.
/// Near the start of the view the sort keeps the first rows only, and it costs
/// less than the table: 59 ms at row 10,000 and 119 ms at row 50,000.
const SORT_TABLE_ROWS: u64 = 100_000;

/// The name that Peruse gives to an attached database.
///
/// The name starts with two low lines, in the same way as the table of an
/// indexed file. A table of the user cannot take the name away, because the
/// name belongs to the database and not to a table inside it. The metadata
/// panel shows the name, so a user can read a second table of the same
/// database in the SQL prompt.
const DB_ALIAS: &str = "__peruse_db";

/// The number of table names that a message names before it stops.
///
/// A database can hold hundreds of tables, and a message of hundreds of names
/// helps nobody.
const NAMES_IN_MESSAGE: usize = 12;

/// The deepest level that the reader of a JSON file examines.
///
/// The reader is a C++ function that calls itself one time for each level. A
/// file that nests deeper than the stack of the thread allows therefore stops
/// the program, and Rust cannot catch that fault.
///
/// A real file of data nests some levels, and not a thousand. This limit is
/// far above each such file, and far below the level that fills the stack.
const MAX_JSON_DEPTH: u32 = 128;

/// The number of rows above which the statistics leave out the most frequent
/// values of a column where almost each value is different.
///
/// That query groups every row of the view, and it is the slow part of the
/// panel: on ten million rows it costs 300 milliseconds, and each other query
/// of the panel costs 30. Below this number of rows the query costs nothing,
/// and the list is still worth a look.
const TOP_VALUES_MIN_ROWS: u64 = 100_000;

/// The number of rows that a search reads in front of the cursor before it reads
/// the remainder of its part.
///
/// The value covers some screens of rows. A match inside it therefore answers
/// the usual search, and the search does not read the rest of the part. Refer to
/// [`Engine::search`].
const SEARCH_WINDOW: u64 = 8192;

/// The largest page, in rows, that DuckDB reads in two steps.
///
/// With a sort or a filter, DuckDB can find the rows of a page from the sort
/// column or the filter column alone, and then read the other columns of those
/// rows only. The default of DuckDB permits that for 50 rows. One request of
/// the grid holds the screen and 250 rows on each side of it, so it is above
/// that default on each terminal. This value covers a terminal of some
/// thousand rows.
const LATE_MATERIALIZATION_ROWS: u64 = 4096;

/// The largest number of threads that examine the files of a set of CSV files
/// at the open operation.
///
/// One call of the sniffer of DuckDB costs about 8 ms on a small file, and most
/// of that time is not work of the processor. A set of 500 files therefore
/// costs four seconds on one thread. Refer to [`Engine::pin_csv`].
const SNIFF_THREADS: usize = 8;

/// The smallest set of Parquet files that the engine reads without
/// `union_by_name`. Refer to [`Engine::pin_parquet_set`].
///
/// The comparison of the schemas costs some milliseconds and more for each
/// file, and `union_by_name` costs less than one millisecond for each file in
/// each statement. At 100 files of 2000 rows, the open operation costs the same
/// with the comparison and without it, and each later statement costs about 20
/// percent less. A smaller set would wait longer for its first screen.
const PIN_PARQUET_FILES: usize = 100;

/// The options that control how the engine opens a file.
#[derive(Clone, Debug, Default)]
pub struct OpenOptions {
    /// The number of threads that DuckDB can use. The default is one thread
    /// for each processor core.
    pub threads: Option<usize>,
    /// The quantity of memory that DuckDB can use before it writes temporary
    /// data to the disk.
    pub memory_limit: Option<String>,
    /// Read each CSV column as text. Use this option when the type detection
    /// of DuckDB gives a wrong result.
    pub all_varchar: bool,
    /// Skip each CSV row that DuckDB cannot read.
    pub ignore_errors: bool,
    /// The CSV delimiter. This value replaces the delimiter that the sniffer
    /// finds and the delimiter that the file extension gives.
    pub delimiter: Option<char>,
    /// Set this option to `true` when the first CSV row holds the column
    /// names, and to `false` when it holds data. `None` lets the sniffer
    /// decide.
    pub header: Option<bool>,
    /// The number of rows that the CSV sniffer examines. The value `-1` makes
    /// the sniffer read the full file.
    pub sample_size: Option<i64>,
    /// The table of a database that the view `src` reads.
    ///
    /// A database holds many tables, and the grid shows one of them. The
    /// option `--table` gives the name, as `sales` or as `main.sales`. The
    /// value has no meaning for a file, because a file holds one table.
    pub table: Option<String>,
}

/// One table or one view of a database that Peruse can open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DbTable {
    /// The schema that holds it, such as `main`.
    pub schema: String,
    /// The name of the table or the view.
    pub name: String,
    /// `true` for a view.
    pub is_view: bool,
    /// The number of rows, when the catalog of the database holds that number
    /// already.
    ///
    /// The value is `None` for a view, and for a table that the catalog does
    /// not measure. Peruse never counts the rows of a table to fill a list: a
    /// database can hold hundreds of tables, and one count of each of them
    /// would read the whole database before the first frame.
    pub rows: Option<u64>,
}

impl DbTable {
    /// Gives the name that a person reads, such as `main.sales`.
    pub fn label(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }

    /// Gives the name that a statement needs: the database, the schema and the
    /// table, each in quotation marks.
    ///
    /// The marks make a name with a space, with a capital letter or with a
    /// full stop work in the same way as a plain name.
    pub fn qualified(&self) -> String {
        format!(
            "{}.{}.{}",
            quote_ident(DB_ALIAS),
            quote_ident(&self.schema),
            quote_ident(&self.name)
        )
    }

    /// Gives `true` when the text names this table.
    ///
    /// The text is `sales` or `main.sales`. DuckDB reads an identifier without
    /// regard to the case of its letters, and so does this test.
    fn is_named(&self, want: &str) -> bool {
        let want = want.trim();
        self.name.eq_ignore_ascii_case(want) || self.label().eq_ignore_ascii_case(want)
    }
}

/// What the detail band of the grid knows about one column.
///
/// The band draws a few short rows under the row of column names. It needs
/// fewer facts than the column inspector, and it needs them for every column
/// that the grid draws, so the facts of all the columns arrive in one answer.
/// Refer to [`Engine::column_band`].
///
/// The facts describe the current view. A filter or a statement of the user
/// therefore changes them, exactly as it changes the rows.
#[derive(Clone, Debug, Default)]
pub struct ColumnBrief {
    /// The name of the column.
    pub column: String,
    /// The number of rows in the view.
    pub n_total: u64,
    /// The number of rows where the value is not NULL.
    pub n_present: u64,
    /// The estimated number of different values.
    ///
    /// The value is `None` when nothing measured it. The footer of a Parquet
    /// file gives the count of the rows and the count of the NULL values, and it
    /// gives no count of the different values. Refer to [`footer_briefs`].
    pub n_distinct: Option<u64>,
    /// The smallest value, as text. The value is `None` when the type of the
    /// column has no order, and when each value of the column is NULL.
    pub min: Option<String>,
    /// The largest value, as text.
    pub max: Option<String>,
}

impl ColumnBrief {
    /// Gives the number of rows where the value is NULL.
    pub fn null_count(&self) -> u64 {
        self.n_total.saturating_sub(self.n_present)
    }

    /// Gives the percentage of the rows where the value is NULL.
    pub fn null_pct(&self) -> f64 {
        if self.n_total == 0 {
            0.0
        } else {
            self.null_count() as f64 * 100.0 / self.n_total as f64
        }
    }
}

/// Builds the facts of the detail band from the footer of a Parquet file.
///
/// The footer holds the number of rows of the file and the number of NULL values
/// of each column, and [`Engine::file_meta`] reads them with no scan of the
/// data. The compact band shows the type and the NULL share only, so those facts
/// are all that it needs. The band then costs no query at all, also on a file of
/// some gigabytes.
///
/// The function gives `None` when the footer cannot answer for every column:
///
/// * The file is not a Parquet file, so it has no footer.
/// * The footer names a value inside a structure by its path, such as
///   `actor.login`. It therefore holds no row for the column `actor`.
/// * The writer of the file left the NULL count out.
///
/// The caller then measures the columns with [`Engine::column_band`]. The facts
/// of the footer describe the whole file, so a caller must not use them for a
/// view with a filter or with a statement of the user.
pub fn footer_briefs(meta: &FileMeta, columns: &[Column]) -> Option<Vec<ColumnBrief>> {
    let n_total = meta.parquet.as_ref()?.num_rows;
    let mut out = Vec::with_capacity(columns.len());
    for c in columns {
        let f = meta.columns.iter().find(|f| f.name == c.name)?;
        // A set of files with `union_by_name` can hold a column in one file and
        // not in another. The rows of the other file are NULL in the view, and
        // the footer of that file counts none of them. The NULL count of the
        // footer is then too small, so the footer cannot answer.
        if f.rows != n_total {
            return None;
        }
        let nulls = f.null_count?;
        out.push(ColumnBrief {
            column: c.name.clone(),
            n_total,
            n_present: n_total.saturating_sub(nulls),
            n_distinct: None,
            min: None,
            max: None,
        });
    }
    Some(out)
}

/// One open connection to DuckDB, and the file or the files behind it.
pub struct Engine {
    conn: Connection,
    /// The file or the files that the engine reads.
    pub source: Source,
    /// The `read_parquet(...)` call or `read_csv(...)` call behind the view
    /// `src`. Each statement of Peruse reads the file through this call.
    ///
    /// For a file of text, the call names the dialect and every column, so that
    /// DuckDB does not examine the file again for each statement.
    scan_expr: String,
    /// The short form of the read call, for the metadata panel.
    ///
    /// The text of `scan_expr` runs to some kilobytes on a wide file of text. A
    /// panel cannot show such a text, and a redraw must not wrap it. This field
    /// holds the call that finds the columns for itself. It reads the same rows,
    /// because Peruse takes the columns of `scan_expr` from that same reader.
    read_expr: String,
    /// True after the engine copies a CSV file into a table.
    pub indexed: bool,
    /// The name and the type of each column of the whole file.
    ///
    /// Each statement against a file of text makes DuckDB read the file with
    /// its sniffer again, and that sniffer is the slow part of an open. On a
    /// file of 1000 columns one `DESCRIBE` costs four seconds. The open
    /// operation reads the schema one time and keeps it here, so a caller
    /// that asks for the schema of the whole file waits for nothing.
    ///
    /// A filter and a sort do not change the columns, so this value serves
    /// each view that reads the file itself. A view that holds a statement
    /// of the user has its own columns, and it reads them each time.
    base_schema: Schema,
    /// The dialect of a CSV file, from the sniffer call of the open operation.
    ///
    /// The metadata panel shows these values. With this copy, the panel needs
    /// no second sniffer call, and that call costs 50 milliseconds on a file of
    /// 258 MB. The value is `None` for a format that has no dialect, and for a
    /// set of CSV files whose files differ. Refer to [`Engine::pin_csv`].
    csv_dialect: Option<CsvMeta>,
    /// The table that the view `src` reads, for a database source.
    ///
    /// The value is `None` for a file. A file holds one table, and that table
    /// has no name of its own.
    table: Option<DbTable>,
    /// The statement of the view [`ORDER_VIEW`], or `None` when the source
    /// gives no position of a row. Refer to [`Engine::define_order_view`].
    order_view: Option<String>,
    /// True when the view [`ORDER_VIEW`] gives the position of each row in the
    /// file. The engine makes that view at the first sorted request. Refer to
    /// [`Engine::ordered`].
    ordered: OnceLock<bool>,
    /// The statement that filled [`SORT_TABLE`], or `None` when that table
    /// holds no rows of the source now. Refer to [`Engine::sorted_window`].
    sort_table: Mutex<Option<String>>,
    /// Open handles that keep the source files read-only for the session.
    ///
    /// This is Layer D of the read-only promise, on Windows only. Each handle
    /// is open with a share mode that lets another program read the file but
    /// not write it and not delete it, so no program can change the data under
    /// Peruse while Peruse shows it. The handles close when the engine closes,
    /// which is when the session ends or the user opens another file. Refer to
    /// [`read_only_locks`]. On Linux and macOS the field is empty, because
    /// those systems have no equivalent of this share mode. Refer to
    /// `docs/read-only-guard.md`.
    // The handles are held only for their effect on the file system, and never
    // read, so the field is dead code to the compiler.
    #[allow(dead_code)]
    locks: Vec<std::fs::File>,
    /// Temporary directory created for this engine, cleaned up after `conn`
    /// drops so DuckDB releases all spill files first.
    #[allow(dead_code)]
    temp_dir: TempDirGuard,
}

/// What the DuckDB CSV sniffer found about a file.
struct CsvSniff {
    /// The dialect, in the form that the metadata panel shows. The text of each
    /// character is the text of the sniffer, and not a normal form.
    meta: CsvMeta,
    /// The character that starts a comment row, as the sniffer writes it.
    /// [`CsvMeta`] does not hold this value, because no panel shows it.
    comment: String,
    /// The name and the SQL type of each column, in the order of the file.
    columns: Vec<(String, String)>,
}

impl CsvSniff {
    /// Gives `true` when two files have the same dialect and the same columns,
    /// in the same order and with the same types.
    ///
    /// The field `prompt` holds the name of the file, so the test leaves it
    /// out. One read call with these values then reads each of the two files in
    /// the same way as the sniffer of each file would.
    fn same_as(&self, other: &CsvSniff) -> bool {
        let (a, b) = (&self.meta, &other.meta);
        a.delimiter == b.delimiter
            && a.quote == b.quote
            && a.escape == b.escape
            && a.new_line == b.new_line
            && a.skip_rows == b.skip_rows
            && a.has_header == b.has_header
            && a.date_format == b.date_format
            && a.timestamp_format == b.timestamp_format
            && self.comment == other.comment
            && self.columns == other.columns
    }
}

/// Normalizes a path for DuckDB.
///
/// On Windows, `tidy_path` removes the verbatim `\\?\` prefix and changes
/// backslashes to forward slashes. On other systems, a backslash is an
/// ordinary character of a file name, so `tidy_path` leaves the path as it is.
fn db_path(p: &Path) -> String {
    source::tidy_path(p)
}

/// Gives `true` when a compressed JSON file nests deeper than
/// [`MAX_JSON_DEPTH`] in a record that the reader examines.
///
/// The test of [`source::json_depth_over`] reads the bytes of the file, and
/// the bytes of a compressed file are not JSON. A file of 80 bytes can then
/// hold 3000 levels, and it stops the program. Peruse holds no decompressor,
/// but DuckDB does. The function `read_json_objects` gives each record as
/// text, and it finds no columns, so it does not call itself for each level.
/// Peruse then counts the levels of each text with a loop.
///
/// The function reads twice the records that the reader examines, as
/// [`source::json_depth_over`] does. A record that DuckDB cannot read gives an
/// error here. The reader then gives the same error, so the function gives
/// `false` and lets the reader report it.
fn compressed_json_too_deep(
    conn: &Connection,
    path: &Path,
    records: Option<u64>,
    ignore_errors: bool,
) -> bool {
    let mut sql = format!("SELECT json FROM read_json_objects({}", quote_str(&db_path(path)));
    if ignore_errors {
        // The reader then skips a bad record and examines the records after
        // it. This read must examine the same records.
        sql.push_str(", ignore_errors = true");
    }
    sql.push(')');
    if let Some(n) = records {
        sql.push_str(&format!(" LIMIT {}", n.saturating_mul(2).max(1)));
    }
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };
    let Ok(mut rows) = stmt.query([]) else {
        return false;
    };
    while let Ok(Some(row)) = rows.next() {
        if let Ok(Some(text)) = row.get::<_, Option<String>>(0)
            && source::json_text_depth_over(text.as_bytes(), MAX_JSON_DEPTH as usize)
        {
            return true;
        }
    }
    false
}

/// Turns the message of a failed open into a message that names the options of
/// Peruse.
///
/// DuckDB writes a long message when its sniffer cannot read a file of text. That
/// message is correct, and it lists about ten fixes in the words of DuckDB:
/// `ignore_errors=true`, `strict_mode=false`, `delimiter=','`. Peruse has an
/// option for each fix that a user of Peruse can apply, and the message of DuckDB
/// names none of them. This function therefore says what to type.
///
/// The words of DuckDB stay at the end. The first lines of that message name the
/// delimiters and the quotation marks that the sniffer tried, and a reader who
/// knows DuckDB wants to see them.
///
/// Each other failure keeps its own message with the name of the file, because
/// only the sniffer has this list of fixes.
fn open_error(input: &str, message: &str) -> anyhow::Error {
    let lower = message.to_ascii_lowercase();
    let from_the_sniffer = lower.contains("automatically detect")
        || lower.contains("sniffing")
        || lower.contains("dialect");
    if !from_the_sniffer {
        return anyhow::anyhow!("{message}").context(format!("opening {input}"));
    }
    anyhow::anyhow!(
        "Peruse cannot work out how {input} is written.\n\n\
         The reader could not find the character between two columns, the \
         quotation mark and the types together. These options tell it what to \
         use:\n\n  \
         --delimiter ';'    the character between two columns. Also tab or space.\n  \
         --no-header        the first row holds data, and not the names.\n  \
         --all-varchar      read every column as text, and guess no type.\n  \
         --ignore-errors    leave out a row that does not fit the others.\n  \
         --sample-size -1   read the whole file before deciding. This is slower.\n\n\
         Two other things give this message. A file of text must use one kind of \
         line ending, and this file can hold both kinds. The file can also be in \
         an encoding that is not UTF-8.\n\n\
         The reader said:\n{}",
        first_lines(message, 3)
    )
}

/// Gives the first `n` lines of a message, with the empty lines left out.
///
/// The full message of DuckDB runs to about twenty lines. The first lines hold
/// the reason, and the rest is the list of fixes that [`open_error`] replaces.
///
/// A line that ends with a colon introduces the lines below it, and those lines
/// are the ones that this function leaves out. Such a line at the end would
/// promise a list that is not there, so the function drops it.
fn first_lines(message: &str, n: usize) -> String {
    let mut kept: Vec<&str> = message
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(n)
        .collect();
    while kept.last().is_some_and(|l| l.ends_with(':')) {
        kept.pop();
    }
    kept.join("\n")
}

/// Writes the paths as a SQL list, for a table function that reads many files.
fn file_list(files: &[PathBuf]) -> String {
    let items: Vec<String> = files.iter().map(|f| quote_str(&db_path(f))).collect();
    format!("[{}]", items.join(", "))
}

/// Changes a DuckDB value into a `u64`. Gives `None` for a value that does not
/// hold a number.
fn to_u64(v: &Value) -> Option<u64> {
    Some(match v {
        Value::TinyInt(x) => (*x).try_into().ok()?,
        Value::SmallInt(x) => (*x).try_into().ok()?,
        Value::Int(x) => (*x).try_into().ok()?,
        Value::BigInt(x) => (*x).try_into().ok()?,
        Value::HugeInt(x) => (*x).try_into().ok()?,
        Value::UTinyInt(x) => *x as u64,
        Value::USmallInt(x) => *x as u64,
        Value::UInt(x) => *x as u64,
        Value::UBigInt(x) => *x,
        Value::UHugeInt(x) => (*x).try_into().ok()?,
        Value::Double(x) => *x as u64,
        Value::Float(x) => *x as u64,
        _ => return None,
    })
}

/// Changes a DuckDB value into an `f64`. Gives `None` for a value that does not
/// hold a number.
fn to_f64(v: &Value) -> Option<f64> {
    Some(match v {
        Value::Float(x) => *x as f64,
        Value::Double(x) => *x,
        Value::TinyInt(x) => *x as f64,
        Value::SmallInt(x) => *x as f64,
        Value::Int(x) => *x as f64,
        Value::BigInt(x) => *x as f64,
        Value::UTinyInt(x) => *x as f64,
        Value::USmallInt(x) => *x as f64,
        Value::UInt(x) => *x as f64,
        Value::UBigInt(x) => *x as f64,
        _ => return None,
    })
}

impl Engine {
    /// Opens one file, or the set of files that a glob pattern selects.
    ///
    /// This function starts DuckDB, finds the format of the data, and makes
    /// the view `src`. It then reads the schema. A bad path or a bad option
    /// therefore gives an error here, and not at the first page request.
    pub fn open(input: &str, opts: &OpenOptions) -> Result<Engine> {
        // Declared before `conn` so `conn` drops first on early error returns.
        let tmp = TempDirGuard::new()?;
        let conn = Connection::open_in_memory().context("starting DuckDB")?;
        configure(&conn, opts, tmp.path())?;

        let files = resolve_files(&conn, input)?;
        if files.is_empty() {
            bail!("no files matched {input:?}");
        }
        let (format, ext_delim, compressed) = source::detect(&files[0]);
        // From here, the connection can reach these files and its own
        // temporary directory, and nothing else. The function `glob()` stops
        // when the lock is on, so the lock comes after `resolve_files`.
        lock_down(&conn, &files, format == Format::DuckDb, tmp.path())?;
        let bytes = files
            .iter()
            .filter_map(|f| std::fs::metadata(f).ok())
            .map(|m| m.len())
            .sum();
        let label = files[0]
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| input.to_string());

        let src = Source {
            input: input.to_string(),
            label,
            format,
            files,
            bytes,
            delimiter: opts.delimiter.or(ext_delim),
            compressed,
            // `Engine::open_database` names the table as soon as it chooses
            // one. A file holds one table, and it keeps this value empty.
            table: None,
            local_copy: None,
        };

        // A SQLite file is a database, and the reader for it is an extension
        // that this build does not hold. Without this message, the file would
        // go to the CSV reader, and the user would see a parse failure about a
        // line of binary data.
        if src.format == Format::Sqlite {
            bail!(
                "{}: this is a SQLite database, and Peruse cannot read one yet.\n\
                 Write a table out first, for example:\n  \
                 sqlite3 {} -header -csv \"SELECT * FROM your_table\" > out.csv",
                src.label,
                src.label
            );
        }

        // A glob names a set of files, and each file of a set becomes rows of
        // one table. Two databases cannot join in that way, and a database is
        // not a file that a table function reads at all.
        if src.format == Format::DuckDb
            && (src.is_multi() || (!Path::new(input).is_file() && source::looks_like_glob(input)))
        {
            bail!(
                "{input:?}: Peruse opens one database at a time.\n\
                 Name the database file itself, and choose the table inside it."
            );
        }

        // A database is not a file that a table function reads. Peruse
        // attaches it and points the view `src` at one of its tables. Each
        // other part of Peruse then works with no change.
        if src.format == Format::DuckDb {
            return Engine::open_database(tmp, conn, src, opts);
        }

        // The build of DuckDB inside Peruse holds the readers for Parquet,
        // for text and for JSON. It holds no reader for an Arrow IPC file:
        // the functions `arrow_scan` take a pointer to data in memory, and
        // not the name of a file. Say so, and say what to do about it. The
        // message from the database alone would name a function that the
        // user never wrote.
        if src.format == Format::Arrow {
            bail!(
                "{}: Peruse cannot read an Arrow IPC file yet.\n\
                 Change it to Parquet first, for example:\n  \
                 python -c \"import pyarrow.feather as f, pyarrow.parquet as q; \
                 q.write_table(f.read_table('{}'), 'out.parquet')\"",
                src.label,
                src.label
            );
        }

        // A JSON file that nests very deep stops the program. The reader of
        // DuckDB is a C++ function that calls itself one time for each
        // level, and a stack that is full is not a fault that Rust can
        // catch. Peruse therefore counts the levels with a loop of its own
        // before it gives the file to that reader.
        //
        // The reader examines each file of a set, so each file needs the
        // check, and not the first file only. It examines `sample_size`
        // records of each file, and the value -1 means the whole file.
        if src.format == Format::Json {
            let records = match opts.sample_size {
                None => Some(source::JSON_SAMPLE_RECORDS),
                Some(n) if n < 0 => None,
                Some(n) => Some(n as u64),
            };
            if let Some(deep) = src.files.iter().find(|f| {
                if source::is_compressed(f) {
                    compressed_json_too_deep(&conn, f, records, opts.ignore_errors)
                } else {
                    source::json_depth_over(f, MAX_JSON_DEPTH as usize, records)
                }
            }) {
                let name = deep
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| src.label.clone());
                bail!(
                    "{name}: this file nests deeper than {MAX_JSON_DEPTH} levels.\n\
                     A file that deep stops the reader of DuckDB, so Peruse does not open it."
                );
            }
        }

        let plain = build_read_expr(&src, opts);
        // Layer D: keep the files read-only for the session, on a local disk.
        let locks = read_only_locks(&src.files, false, &crate::remote::System);
        let mut engine = Engine {
            conn,
            source: src,
            scan_expr: String::new(),
            read_expr: plain,
            indexed: false,
            base_schema: Schema::default(),
            csv_dialect: None,
            table: None,
            order_view: None,
            ordered: OnceLock::new(),
            sort_table: Mutex::new(None),
            locks,
            temp_dir: tmp,
        };

        // A file of text and a file of JSON hold no schema. DuckDB therefore
        // examines the file to find the columns, and it does that again for
        // every statement. That examination is the slow part of each request:
        // on a CSV file of 258 MB, one page of 50 rows costs 100 milliseconds,
        // and 92 of those are the examination.
        //
        // Peruse examines the file one time and writes the columns into the read
        // call. Each later statement then reads the file directly, and the same
        // page costs 8 milliseconds. Refer to [`Engine::pin_csv`] and to
        // [`Engine::pin_json`].
        //
        // A set of files needs `union_by_name`, and two files of one set can
        // hold different columns. One column list cannot serve them all, so a
        // set keeps the call that finds the columns for each file.
        let pinned = match engine.source.format {
            Format::Csv => engine.pin_csv(opts),
            Format::Parquet => engine.pin_parquet_set(),
            _ => None,
        };

        // Read the schema now, and keep it. An error message here is more
        // useful to the user than an error message at the first scroll, and
        // each later caller then needs no second read of the file.
        engine.base_schema = match pinned {
            Some(schema) => schema,
            None => {
                let plain = engine.read_expr.clone();
                engine.use_scan_expr(plain)?
            }
        };

        // A file of JSON has no sniffer to ask. Peruse therefore reads the
        // columns with the plain call above, and writes them into the call now.
        if engine.source.format == Format::Json && !engine.source.is_multi() {
            engine.pin_json();
        }
        Ok(engine)
    }

    /// Opens one table of a DuckDB database file.
    ///
    /// The function runs two statements, and nothing else is special about a
    /// database:
    ///
    /// ```text
    /// ATTACH '<path>' AS "__peruse_db" (READ_ONLY);
    /// CREATE OR REPLACE VIEW src AS SELECT * FROM "__peruse_db"."main"."sales";
    /// ```
    ///
    /// From there, paging, the filter, the sort, the search, the statistics,
    /// the record view and `--ddl` all read the view `src`, and none of them
    /// knows what the view holds.
    ///
    /// The flag `READ_ONLY` makes the promise of Peruse stronger here than
    /// anywhere else: the storage engine of DuckDB refuses each write to the
    /// file, so the promise does not rest on the guard over the words of a
    /// statement.
    // `tmp` precedes `conn` so `conn` drops before `tmp` on early error returns.
    fn open_database(
        tmp: TempDirGuard,
        conn: Connection,
        mut src: Source,
        opts: &OpenOptions,
    ) -> Result<Engine> {
        attach_database(&conn, &src)?;
        // Layer B of the read-only promise. A `.duckdb` file can hold a view or
        // a macro whose SQL writes a file. DuckDB runs that SQL when Peruse
        // reads the object, so the check comes before the first read, and a
        // database with a failing object does not open at all.
        check_stored_objects(&conn, &src.label)?;
        let tables = read_tables(&conn)
            .with_context(|| format!("reading the tables of {}", src.label))?;
        let table = choose_table(&src, &tables, opts.table.as_deref())?;
        // The title bar names the table. The name of the file does not say
        // which rows the grid shows.
        src.table = Some(table.label());

        let scan = table.qualified();
        // Layer D: keep the database file and its log read-only for the
        // session, on a local disk.
        let locks = read_only_locks(&src.files, true, &crate::remote::System);
        let mut engine = Engine {
            read_expr: database_read_expr(&src, &table),
            conn,
            source: src,
            scan_expr: String::new(),
            indexed: false,
            base_schema: Schema::default(),
            csv_dialect: None,
            table: Some(table),
            order_view: None,
            ordered: OnceLock::new(),
            sort_table: Mutex::new(None),
            locks,
            temp_dir: tmp,
        };
        // Read the schema now, in the same way as for a file. A name that the
        // database does not hold therefore gives an error here.
        engine.base_schema = engine.use_scan_expr(scan)?;
        Ok(engine)
    }

    /// Gives the table that the view `src` reads, for a database source.
    ///
    /// The value is `None` for a file. The option `--ddl` uses the name of this
    /// table for its `CREATE TABLE` statement.
    pub fn table(&self) -> Option<&DbTable> {
        self.table.as_ref()
    }

    /// Points the view `src` at `expr`, and gives the columns of that view.
    fn use_scan_expr(&mut self, expr: String) -> Result<Schema> {
        let input = self.source.input.clone();
        self.conn
            .execute_batch(&format!("CREATE OR REPLACE VIEW src AS SELECT * FROM {expr}"))
            .map_err(|e| open_error(&input, &e.to_string()))?;
        let schema = self
            .read_schema(&View::default())
            .map_err(|e| open_error(&input, &e.to_string()))?;
        let position = if self.source.format == Format::Parquet {
            // A set of files numbers the rows of each file from 0, so the
            // position of a row also needs the position of its file.
            Some(if self.source.is_multi() {
                "(file_index::BIGINT << 40) + file_row_number"
            } else {
                "file_row_number"
            })
        } else if self.table.as_ref().is_some_and(|t| !t.is_view) {
            Some("rowid")
        } else {
            None
        };
        self.define_order_view(&expr, position, &schema);
        self.scan_expr = expr;
        Ok(schema)
    }

    /// Prepares the view [`ORDER_VIEW`]: each column of `src`, and the
    /// position of each row in the file. A sorted view over the file reads it,
    /// and its sort ends with that position. Refer to [`View::order_by`].
    ///
    /// `position` is an expression over `from` that gives the position from
    /// the metadata: the row number of a Parquet file, or the row id of a
    /// table. It costs almost nothing, because DuckDB reads it only for the
    /// rows that it sorts.
    ///
    /// A file of text has no such expression, and the engine then makes no
    /// view. A sorted view over that file ends its sort with each of its
    /// columns. A number from `row_number()` is also a position, but it costs
    /// too much: on a CSV file of 1.4 GB, a sorted window of 550 rows costs 3.6
    /// s with it, and 0.5 s with each column.
    ///
    /// The file can hold a column with the name of the position, or with the
    /// name that the expression reads. Then that name does not give the
    /// position, and the engine makes no view.
    ///
    /// The engine makes the view at the first sorted request, and not here.
    /// The view reads the metadata of each file again, and on a set of 500
    /// Parquet files that made the open operation 36 ms slower.
    fn define_order_view(&mut self, from: &str, position: Option<&str>, schema: &Schema) {
        // DuckDB compares names with no difference between upper case and
        // lower case.
        let taken = |p: &str| {
            schema.columns.iter().any(|c| {
                let name = c.name.to_ascii_lowercase();
                name == ORDER_COLUMN
                    || ["rowid", "file_row_number", "file_index"]
                        .iter()
                        .any(|n| name == *n && p.contains(n))
            })
        };
        self.order_view = position
            .filter(|p| !taken(p))
            .map(|p| format!("SELECT *, {p} AS {} FROM {from}", quote_ident(ORDER_COLUMN)));
        self.ordered = OnceLock::new();
        // The positions of a sorted view belong to the old rows.
        let held = self.sort_table.get_mut().unwrap_or_else(|e| e.into_inner());
        if held.take().is_some() {
            let _ = self
                .conn
                .execute_batch(&format!("DROP TABLE IF EXISTS {SORT_TABLE}"));
        }
    }

    /// Gives `true` when the view [`ORDER_VIEW`] gives the position of each
    /// row in the file. The first call makes that view.
    fn ordered(&self) -> bool {
        *self.ordered.get_or_init(|| {
            self.order_view.as_ref().is_some_and(|body| {
                self.conn
                    .execute_batch(&format!(
                        "CREATE OR REPLACE VIEW {} AS {body}",
                        quote_ident(ORDER_VIEW)
                    ))
                    .is_ok()
            })
        })
    }

    /// Gives a statement that holds the rows `offset` to `offset + limit` of
    /// a sorted view over the file, in the order of the view, when those rows
    /// come from [`SORT_TABLE`]. Refer to [`SORT_TABLE_ROWS`].
    ///
    /// The table holds the position of each row of the view, in the order of
    /// the view, so the row id of a position is the number of its row in the
    /// view. The engine fills it at the first request past
    /// [`SORT_TABLE_ROWS`], and each later request of the same view uses it.
    /// The table holds one view at a time.
    ///
    /// The result is a view of the statement, with no filter and no sort. Its
    /// rows start at its row 0. `None` tells the caller to use `view` itself.
    fn sorted_window(&self, view: &View, limit: u64, offset: u64) -> Result<Option<View>> {
        guard_view(view)?;
        if !view.is_source() || view.sort.is_empty() || !self.ordered() {
            return Ok(None);
        }
        let ord = quote_ident(ORDER_COLUMN);
        let key = view.select(&ord);
        let mut held = self.sort_table.lock().unwrap_or_else(|e| e.into_inner());
        if held.as_deref() != Some(key.as_str()) {
            if offset.saturating_add(limit) <= SORT_TABLE_ROWS {
                return Ok(None);
            }
            *held = None;
            let sql = format!("CREATE OR REPLACE TEMP TABLE {SORT_TABLE} AS {key}");
            self.conn.execute(&sql, [])?;
            *held = Some(key);
        }
        // The page keeps the order of the row ids, from the `ORDER BY` part.
        let rows = format!(
            "SELECT q.* FROM (SELECT rowid AS __peruse_rank, {ord} FROM {SORT_TABLE} \
             LIMIT {limit} OFFSET {offset}) AS p JOIN {ORDER_VIEW} AS q USING ({ord}) \
             ORDER BY p.__peruse_rank"
        );
        Ok(Some(View {
            base: Base::Sql(rows),
            ..Default::default()
        }))
    }

    /// Gives the view that a statement over the rows of `view` must use.
    ///
    /// A sorted view over the file ends its sort with the position of each
    /// row, from [`ORDER_VIEW`]. A source with no such view becomes the
    /// statement `SELECT * FROM src`, whose sort ends with each of its columns.
    /// The two give the same rows, so the user sees no difference.
    fn sorted_view<'a>(&self, view: &'a View) -> Cow<'a, View> {
        if view.is_source() && !view.sort.is_empty() && !self.ordered() {
            Cow::Owned(View {
                base: Base::Sql("SELECT * FROM src".into()),
                ..view.clone()
            })
        } else {
            Cow::Borrowed(view)
        }
    }

    /// Asks the CSV sniffer one time, and writes the dialect and the columns
    /// into the `read_csv` call.
    ///
    /// The function gives the columns of the new call, and it keeps the dialect
    /// for the metadata panel. It gives `None` when the sniffer fails, when the
    /// new call fails, or when the new call gives columns that are not the
    /// columns of the sniffer. The caller then uses the call with `auto_detect`,
    /// which is the call that Peruse used before this step existed.
    ///
    /// A set of files gets the same call when the sniffer finds the same dialect
    /// and the same columns, in the same order, in each file of the set. The
    /// sniffer then examines each file one time at the open operation. Without
    /// that, the call with `union_by_name` examines each file of the set again
    /// for every statement: over 500 small CSV files, one page cost 640 ms, and
    /// it costs 60 ms with the pinned call. A set whose files differ keeps the
    /// call with `union_by_name`, which reads each file with its own columns.
    ///
    /// One call of the sniffer costs some milliseconds also on a small file, so
    /// the sniffer examines the other files of a set on some threads at the
    /// same time. Refer to [`SNIFF_THREADS`].
    fn pin_csv(&mut self, opts: &OpenOptions) -> Option<Schema> {
        let sniff = self.sniff_csv(&self.source.files[0], opts).ok()?;
        if !self.set_agrees(&sniff, opts) {
            return None;
        }
        let expr = pinned_csv_expr(&self.source, opts, &sniff)?;
        let schema = self.use_scan_expr(expr).ok()?;
        // The sniffer and the read call share one piece of code inside DuckDB,
        // so the columns of the sniffer are the columns that `auto_detect`
        // gives. A difference here shows that the dialect did not arrive
        // correctly, and the plain call is then the safe answer.
        let same = schema.len() == sniff.columns.len()
            && schema
                .columns
                .iter()
                .zip(&sniff.columns)
                .all(|(c, (name, ty))| c.name == *name && c.sql_type == *ty);
        if !same {
            return None;
        }
        self.csv_dialect = Some(sniff.meta);
        Some(schema)
    }

    /// Reads a set of Parquet files without `union_by_name`, when each file
    /// holds the same columns in the same order with the same types.
    ///
    /// With `union_by_name`, DuckDB reads the footer of each file of the set
    /// again for every statement, to find the columns of the set. Over 500
    /// small files that cost about 20 ms for each statement. The plain call
    /// reads the columns of the first file, and each other file when it reads
    /// its rows. The plain call is correct only for files that agree, so the
    /// engine compares the schema of each file one time here, in one
    /// statement. A set whose files differ keeps `union_by_name`.
    ///
    /// The function gives `None` for a set of fewer than
    /// [`PIN_PARQUET_FILES`] files, and for a set that keeps the call with
    /// `union_by_name`.
    fn pin_parquet_set(&mut self) -> Option<Schema> {
        if self.source.files.len() < PIN_PARQUET_FILES || !self.parquet_set_agrees() {
            return None;
        }
        let list = file_list(&self.source.files);
        self.use_scan_expr(format!("read_parquet({list})")).ok()
    }

    /// Gives `true` when each Parquet file of the set holds the same columns,
    /// in the same order, with the same types.
    fn parquet_set_agrees(&self) -> bool {
        self.parquet_schemas().is_some_and(|mut schemas| {
            let first = schemas.pop();
            schemas.iter().all(|s| Some(s) == first.as_ref())
        })
    }

    /// Reads the elements of the schema of each Parquet file of the set.
    ///
    /// Each list holds the position, the name, the type, and the count of the
    /// elements inside a nested one, in the order of the positions.
    fn parquet_schemas(&self) -> Option<Vec<Vec<(i64, String)>>> {
        let list = file_list(&self.source.files);
        // Each element of the schema of a file, with its position: the name,
        // the type, and the count of the elements inside a nested one. The
        // comparison is in Rust, because an aggregate in DuckDB costs some
        // milliseconds more, also on a set of two files.
        let sql = format!(
            "SELECT file_name, column_id, name || chr(31) || coalesce(duckdb_type, '') || chr(31) \
               || coalesce(repetition_type, '') || chr(31) || coalesce(num_children::VARCHAR, '') \
             FROM parquet_schema({list})"
        );
        let mut files: HashMap<String, Vec<(i64, String)>> = HashMap::new();
        let mut stmt = self.conn.prepare(&sql).ok()?;
        let mut rows = stmt.query([]).ok()?;
        while let Some(r) = rows.next().ok()? {
            let element = (r.get(1).ok()?, r.get(2).ok()?);
            files.entry(r.get(0).ok()?).or_default().push(element);
        }
        if files.len() != self.source.files.len() {
            return None;
        }
        Some(
            files
                .into_values()
                .map(|mut s| {
                    s.sort_unstable();
                    s
                })
                .collect(),
        )
    }

    /// Asks the DuckDB sniffer for the dialect and the columns of a CSV file.
    ///
    /// The sniffer gets the same options as the read call. The two therefore
    /// agree about the file.
    fn sniff_csv(&self, file: &Path, opts: &OpenOptions) -> Result<CsvSniff> {
        sniff_csv_on(&self.conn, file, self.source.delimiter, opts)
    }

    /// Gives `true` when the sniffer finds the dialect and the columns of
    /// `first` in each other file of the set.
    ///
    /// Each thread uses a connection of its own to the same database, and it
    /// examines one part of the files. The first difference stops each thread.
    fn set_agrees(&self, first: &CsvSniff, opts: &OpenOptions) -> bool {
        use std::sync::atomic::{AtomicBool, Ordering};
        let rest = &self.source.files[1..];
        if rest.is_empty() {
            return true;
        }
        let cap = opts.threads.unwrap_or(SNIFF_THREADS).clamp(1, SNIFF_THREADS);
        let chunk = rest.len().div_ceil(cap.min(rest.len()));
        let delimiter = self.source.delimiter;
        let differ = AtomicBool::new(false);
        let mut conns = Vec::new();
        for _ in rest.chunks(chunk) {
            match self.conn.try_clone() {
                Ok(c) => conns.push(c),
                Err(_) => return false,
            }
        }
        std::thread::scope(|scope| {
            for (part, conn) in rest.chunks(chunk).zip(conns) {
                let differ = &differ;
                scope.spawn(move || {
                    for f in part {
                        if differ.load(Ordering::Relaxed) {
                            return;
                        }
                        let same = sniff_csv_on(&conn, f, delimiter, opts)
                            .is_ok_and(|other| first.same_as(&other));
                        if !same {
                            differ.store(true, Ordering::Relaxed);
                            return;
                        }
                    }
                });
            }
        });
        !differ.load(Ordering::Relaxed)
    }

    /// Writes the columns that Peruse read into the `read_json` call.
    ///
    /// The JSON reader of DuckDB finds the fields and their types for every
    /// statement, in the same way as the CSV sniffer. On a file of 95 MB, one
    /// page of 50 rows costs 74 milliseconds with the plain call, and 9 with the
    /// pinned call.
    ///
    /// The function keeps the plain call when the pinned call fails, or when it
    /// gives different columns.
    fn pin_json(&mut self) {
        let want = self.base_schema.clone();
        let Some(expr) = pinned_json_expr(&self.source, &want) else {
            return;
        };
        let plain = self.scan_expr.clone();
        match self.use_scan_expr(expr) {
            Ok(got) if same_columns(&got, &want) => {}
            // Point the view back at the call that worked. The schema in
            // `base_schema` is the schema of that call already.
            _ => {
                let _ = self.use_scan_expr(plain);
            }
        }
    }

    /// Gives the name and the type of each column of the whole file.
    pub fn base_schema(&self) -> &Schema {
        &self.base_schema
    }

    /// Gives a handle that stops the query that runs now.
    ///
    /// Another thread can hold this handle and use it safely.
    pub fn interrupt_handle(&self) -> Arc<InterruptHandle> {
        self.conn.interrupt_handle()
    }

    /// Gives the name and the type of each column. This function reads no rows.
    ///
    /// A view that reads the file itself gets the schema that the open
    /// operation found. A filter and a sort remove rows, and they do not
    /// change the columns, so that schema is the right one for each of them.
    /// This saves a read of the file, and on a file of text that read runs
    /// the sniffer of DuckDB again.
    pub fn describe(&self, view: &View) -> Result<Schema> {
        guard_view(view)?;
        if view.is_source() && !self.base_schema.is_empty() {
            return Ok(self.base_schema.clone());
        }
        self.read_schema(view)
    }

    /// Reads the name and the type of each column from the database.
    fn read_schema(&self, view: &View) -> Result<Schema> {
        self.read_schema_inner(view).map_err(explain_lock)
    }

    fn read_schema_inner(&self, view: &View) -> Result<Schema> {
        let sql = view.describe_sql();
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        let mut columns = Vec::new();
        while let Some(r) = rows.next()? {
            let name: String = r.get(0)?;
            let ty: String = r.get(1)?;
            let nullable: Option<String> = r.get(2)?;
            // The statement DESCRIBE puts "YES" or "NO" in the column `null`.
            let nullable = nullable.as_deref() != Some("NO");
            columns.push(Column::new(name, ty, nullable));
        }
        Ok(Schema { columns })
    }

    /// Reads one page of rows: `limit` rows that start at the row `offset`.
    ///
    /// DuckDB changes each value into text, so the grid can draw the page
    /// without more work.
    pub fn page(&self, view: &View, schema: &Schema, limit: u32, offset: u64) -> Result<RowPage> {
        guard_view(view)?;
        if schema.is_empty() {
            return Ok(RowPage::new(offset, 0, Vec::new()));
        }
        let ncols = schema.len();
        let sql = match self.sorted_window(view, u64::from(limit), offset)? {
            Some(window) => window.page_sql(schema, limit, 0),
            None => self.sorted_view(view).page_sql(schema, limit, offset),
        };
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        let mut cells: Vec<Option<String>> = Vec::with_capacity(limit as usize * ncols);
        while let Some(r) = rows.next()? {
            for i in 0..ncols {
                cells.push(r.get::<_, Option<String>>(i)?);
            }
        }
        Ok(RowPage::new(offset, ncols, cells))
    }

    /// Reads one page of rows, with the columns `cols` of the schema only.
    ///
    /// `cols` is a range of positions in the schema, from `cols.0` up to, and
    /// not including, `cols.1`. The value `None` reads every column, in the
    /// same way as [`Engine::page`]. The page then knows the position of its
    /// first column. Refer to [`RowPage::first_col`].
    ///
    /// A wide file needs this. Each column of a statement costs time in
    /// DuckDB whatever the number of rows is: on a Parquet file of 1000
    /// columns, one page of 50 rows of each column cost 330 ms, and the same
    /// page of 20 columns cost 20 ms. The grid shows some tens of columns.
    ///
    /// The range always holds one column at the minimum. A page of no columns
    /// would hold no rows, and the grid would read that as the end of the view.
    pub fn page_columns(
        &self,
        view: &View,
        schema: &Schema,
        cols: Option<(usize, usize)>,
        limit: u32,
        offset: u64,
    ) -> Result<RowPage> {
        let n = schema.len();
        let Some((lo, hi)) = cols else {
            return self.page(view, schema, limit, offset);
        };
        if n == 0 {
            return self.page(view, schema, limit, offset);
        }
        let lo = lo.min(n - 1);
        let hi = hi.min(n).max(lo + 1);
        if lo == 0 && hi == n {
            return self.page(view, schema, limit, offset);
        }
        let part = Schema {
            columns: schema.columns[lo..hi].to_vec(),
        };
        let mut page = self.page(view, &part, limit, offset)?;
        page.first_col = lo;
        Ok(page)
    }

    /// Counts the rows in the view.
    pub fn count(&self, view: &View) -> Result<u64> {
        guard_view(view)?;
        // DuckDB reads count(*) of a Parquet file directly from the footer. A
        // view with no filter therefore needs no scan and no special case.
        let sql = view.count_sql();
        let v: Value = self.conn.query_row(&sql, [], |r| r.get(0))?;
        Ok(to_u64(&v).unwrap_or(0))
    }

    /// Reads one cell for the cell inspector, capped at
    /// [`crate::query::MAX_INSPECT_CHARS`].
    ///
    /// A page holds a short form of a long value. This function gives the full
    /// value up to the inspector cap and adds a truncation notice beyond it.
    pub fn cell(&self, view: &View, column: &str, row: u64) -> Result<Option<String>> {
        guard_view(view)?;
        let sql = match self.sorted_window(view, 1, row)? {
            Some(window) => window.cell_sql(column, 0),
            None => self.sorted_view(view).cell_sql(column, row),
        };
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        match rows.next()? {
            Some(r) => match r.get::<_, Option<String>>(0)? {
                Some(mut s) if s.chars().count() > crate::query::MAX_INSPECT_CHARS => {
                    let cut = s
                        .char_indices()
                        .nth(crate::query::MAX_INSPECT_CHARS)
                        .map(|(i, _)| i)
                        .unwrap_or(s.len());
                    s.truncate(cut);
                    s.push_str(&format!(
                        "\n\n[truncated at {} chars]",
                        source::human_count(crate::query::MAX_INSPECT_CHARS as u64)
                    ));
                    Ok(Some(s))
                }
                other => Ok(other),
            },
            None => Ok(None),
        }
    }

    /// Applies the settings that DuckDB can change while it runs.
    ///
    /// The settings page uses this function. Without it, a change to the
    /// threads or to the memory limit would need a restart of the program,
    /// and the user could not see the result of the change.
    ///
    /// The statement `SET` is one that [`crate::sql_guard`] refuses. That
    /// guard reads the statements of the **user**. This statement comes from
    /// Peruse, it names one setting of the engine, and it writes no data.
    pub fn apply_settings(&self, threads: Option<usize>, memory_limit: Option<&str>) -> Result<()> {
        let mut sql = String::new();
        if let Some(n) = threads {
            // A value of zero would stop DuckDB from running any query.
            let n = n.max(1);
            sql.push_str(&format!("SET threads TO {n};\n"));
        }
        if let Some(m) = memory_limit {
            let m = m.trim();
            if !m.is_empty() {
                sql.push_str(&format!("SET memory_limit = {};\n", quote_str(m)));
            }
        }
        if sql.is_empty() {
            return Ok(());
        }
        self.conn.execute_batch(&sql)?;
        Ok(())
    }

    /// Gives the value that DuckDB uses now for one of its settings.
    pub fn current_setting(&self, name: &str) -> Option<String> {
        self.conn
            .query_row(
                &format!("SELECT CAST(current_setting({}) AS VARCHAR)", quote_str(name)),
                [],
                |r| r.get::<_, String>(0),
            )
            .ok()
    }

    /// Reads one complete row as JSON, for the record view.
    ///
    /// The function gives `None` when the view holds no row at that offset.
    pub fn row_json(&self, view: &View, schema: &Schema, row: u64) -> Result<Option<String>> {
        guard_view(view)?;
        let sql = match self.sorted_window(view, 1, row)? {
            Some(window) => window.row_json_sql(schema, 0),
            None => self.sorted_view(view).row_json_sql(schema, row),
        };
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        match rows.next()? {
            Some(r) => Ok(r.get::<_, Option<String>>(0)?),
            None => Ok(None),
        }
    }

    /// Finds the rows that contain `needle` in one column or more.
    ///
    /// The scan starts at the row `from_row` and examines `scan_rows` rows.
    /// The function gives the offset of each row that matches in ascending
    /// order, and it gives `limit` offsets at the most. With `descending`, it
    /// takes the last `limit` matches in the range, nearest the end, and
    /// reverses them back to ascending order. For the reason that the scan has
    /// a limit, refer to [`View::search_sql`].
    #[allow(clippy::too_many_arguments)]
    pub fn search(
        &self,
        view: &View,
        schema: &Schema,
        needle: &str,
        from_row: u64,
        scan_rows: u64,
        limit: u32,
        descending: bool,
    ) -> Result<Vec<u64>> {
        guard_view(view)?;
        if limit == 0 || scan_rows == 0 {
            return Ok(Vec::new());
        }
        // Read a small window near the cursor first.
        //
        // The statement holds `ORDER BY off`, because the caller needs the
        // matches in the order of the view. The database must therefore read
        // every row of the part before it can give the first match, and one
        // search over 250,000 rows costs 90 milliseconds.
        //
        // A match near the cursor is the usual case. With a window of a few
        // thousand rows near the cursor, that search costs 2 milliseconds. A
        // window that fills the limit answers the request, and the remainder
        // stays unread.
        //
        // A window that does not fill the limit costs a scan of the window. The
        // remainder is then one more statement, so a search that finds nothing
        // reads 3 percent more rows than it read before.
        //
        // A sorted view reads its part in one statement. Each window would need
        // its own sort of the whole view, and two sorts cost more than one scan.
        let first = if view.sort.is_empty() {
            SEARCH_WINDOW.min(scan_rows)
        } else {
            scan_rows
        };

        let sorted = self.sorted_view(view);
        let mut out: Vec<u64> = Vec::new();
        let mut done = 0u64;
        let mut window = first;
        while done < scan_rows && out.len() < limit as usize {
            let take = window.min(scan_rows - done);
            let need = limit - out.len() as u32;
            let start = if descending {
                from_row + scan_rows - done - take
            } else {
                from_row + done
            };
            let sql = sorted.search_sql(schema, needle, start, take, need, descending);
            if sql.is_empty() {
                // No column of the view holds text that a search can read.
                return Ok(Vec::new());
            }
            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                if let Some(n) = to_u64(&r.get::<_, Value>(0)?) {
                    out.push(n);
                }
            }
            done += take;
            // The window near the cursor is small. The remainder is one statement.
            window = scan_rows - done;
        }
        if descending {
            out.reverse();
        }
        Ok(out)
    }

    /// Calculates the statistics of one column, for the column inspector.
    ///
    /// The value `top_k` gives the number of frequent values to collect. The
    /// value 0 collects none. A column of numbers also gets a histogram.
    pub fn column_stats(&self, view: &View, column: &Column, top_k: u32) -> Result<ColumnStats> {
        guard_view(view)?;
        let sql = view.stats_sql(&column.name, column.kind);
        // A column of numbers gets two more values: the two edges of the
        // histogram. They arrive with the statistics, so the column is read one
        // time and not two times.
        let numeric = column.kind == CellKind::Number;
        let mut bounds: (Option<f64>, Option<f64>) = (None, None);
        let mut stats: ColumnStats = self.conn.query_row(&sql, [], |r| {
            if numeric {
                bounds = (
                    r.get::<_, Value>(7).ok().as_ref().and_then(to_f64),
                    r.get::<_, Value>(8).ok().as_ref().and_then(to_f64),
                );
            }
            Ok(ColumnStats {
                column: column.name.clone(),
                sql_type: column.sql_type.clone(),
                kind: Some(CellKindWrapper(column.kind)),
                n_total: to_u64(&r.get::<_, Value>(0)?).unwrap_or(0),
                n_present: to_u64(&r.get::<_, Value>(1)?).unwrap_or(0),
                n_distinct: to_u64(&r.get::<_, Value>(2)?).unwrap_or(0),
                min: r.get::<_, Option<String>>(3)?,
                max: r.get::<_, Option<String>>(4)?,
                avg: r.get::<_, Option<String>>(5)?,
                std: r.get::<_, Option<String>>(6)?,
                top: Vec::new(),
                histogram: None,
            })
        })?;

        // The function approx_count_distinct gives an estimate, and the
        // estimate can be too large on a small input. A column cannot have
        // more distinct values than it has rows that are not NULL.
        stats.n_distinct = stats.n_distinct.min(stats.n_present);

        // The most frequent values of a column of keys say nothing: each
        // value occurs one time. That query is also the slow part of the
        // panel, because it groups every row of the view. On ten million
        // rows it costs 300 milliseconds, and each other query of the panel
        // costs 30. A column where almost each value is different therefore
        // does not get it.
        //
        // The panel already writes "every sampled value occurs once" for a
        // list of counts of one, and an empty list reads the same way.
        //
        // A small view keeps the list. The query costs nothing there, and a
        // user who looks at a hundred rows still wants to see them.
        let nearly_unique = stats.n_present >= TOP_VALUES_MIN_ROWS
            && stats.n_distinct * 4 > stats.n_present * 3;
        if top_k > 0 && !nearly_unique {
            stats.top = self.top_values(view, &column.name, top_k)?;
        }
        if numeric {
            stats.histogram = self.histogram(view, &column.name, bounds, 24)?;
        }
        Ok(stats)
    }

    /// Measures each column that the detail band draws, in one query.
    ///
    /// One query covers every column. The number of columns is bounded by the
    /// width of the terminal, so the query stays small, and the database reads
    /// the view one time for all of the columns. Refer to [`View::band_sql`].
    ///
    /// A caller that draws the compact band over a plain Parquet file needs no
    /// query at all. Refer to [`footer_briefs`].
    pub fn column_band(
        &self,
        view: &View,
        columns: &[Column],
        values: bool,
    ) -> Result<Vec<ColumnBrief>> {
        guard_view(view)?;
        if columns.is_empty() {
            return Ok(Vec::new());
        }
        let sql = view.band_sql(columns, values);
        // The count of the rows comes first. Each column then gives one value
        // without `values`, and four with it. Refer to `View::band_sql`.
        let stride = if values { 4 } else { 1 };
        let mut out: Vec<ColumnBrief> = Vec::with_capacity(columns.len());
        self.conn.query_row(&sql, [], |r| {
            let n_total = to_u64(&r.get::<_, Value>(0)?).unwrap_or(0);
            for (i, c) in columns.iter().enumerate() {
                let at = 1 + i * stride;
                let n_present = to_u64(&r.get::<_, Value>(at)?).unwrap_or(0);
                let (n_distinct, min, max) = if values {
                    let distinct = to_u64(&r.get::<_, Value>(at + 1)?).unwrap_or(0);
                    (
                        // The function approx_count_distinct gives an estimate,
                        // and the estimate can be a little too large on a small
                        // input. A column cannot hold more different values than
                        // it holds rows that are not NULL.
                        Some(distinct.min(n_present)),
                        r.get::<_, Option<String>>(at + 2)?,
                        r.get::<_, Option<String>>(at + 3)?,
                    )
                } else {
                    // The compact band draws none of these three. `None` says
                    // that Peruse did not measure them, so the detailed band asks
                    // again instead of drawing a blank.
                    (None, None, None)
                };
                out.push(ColumnBrief {
                    column: c.name.clone(),
                    n_total,
                    n_present,
                    n_distinct,
                    min,
                    max,
                });
            }
            Ok(())
        })?;
        Ok(out)
    }

    /// Reads the `k` most frequent values of one column.
    fn top_values(&self, view: &View, column: &str, k: u32) -> Result<Vec<(Option<String>, u64)>> {
        let sql = view.top_values_sql(column, k);
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let v: Option<String> = r.get(0)?;
            let n = to_u64(&r.get::<_, Value>(1)?).unwrap_or(0);
            out.push((v, n));
        }
        Ok(out)
    }

    /// Counts the values of one column in `bins` buckets of equal width.
    ///
    /// The caller gives the two edges of the histogram. They come from the
    /// statistics query, which reads the column one time for the statistics and
    /// the edges together.
    fn histogram(
        &self,
        view: &View,
        column: &str,
        bounds: (Option<f64>, Option<f64>),
        bins: u32,
    ) -> Result<Option<Histogram>> {
        let (Some(lo), Some(hi)) = bounds else {
            return Ok(None); // each value in the column is NULL
        };
        // A column with one value only has no distribution to draw. A column
        // of infinite values, or of finite values whose difference overflows
        // or underflows `f64`, gives a bucket width that is not finite or zero.
        if bins == 0 || !lo.is_finite() || !hi.is_finite() || hi <= lo {
            return Ok(None);
        }
        let span = hi - lo;
        let width = span / f64::from(bins);
        if !span.is_finite() || !width.is_finite() || width <= 0.0 {
            return Ok(None);
        }

        let sql = view.histogram_sql(column, lo, hi, bins);
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        let mut buckets = vec![0u64; bins as usize];
        while let Some(r) = rows.next()? {
            let b = to_u64(&r.get::<_, Value>(0)?).unwrap_or(0) as usize;
            let n = to_u64(&r.get::<_, Value>(1)?).unwrap_or(0);
            if b < buckets.len() {
                buckets[b] = n;
            }
        }
        Ok(Some(Histogram { lo, hi, buckets }))
    }

    /// Reads the metadata of the file.
    ///
    /// For a Parquet file, the answers come from the footer. The size of the
    /// file therefore does not change the cost of this function.
    pub fn file_meta(&self) -> Result<FileMeta> {
        let files: Vec<FileEntry> = self
            .source
            .files
            .iter()
            .map(|p| FileEntry {
                path: db_path(p),
                bytes: std::fs::metadata(p).map(|m| m.len()).unwrap_or(0),
            })
            .collect();

        let mut meta = FileMeta {
            format: self.source.format,
            files,
            bytes_on_disk: self.source.bytes,
            parquet: None,
            csv: None,
            columns: Vec::new(),
        };

        match self.source.format {
            Format::Parquet => {
                // The facts of each column come first. The sizes of the whole
                // file and the list of the encodings come from them, so the
                // panel needs two statements fewer over the footer.
                meta.columns = self.parquet_column_stats().unwrap_or_default();
                meta.parquet = Some(self.parquet_meta(&meta.columns)?);
            }
            Format::Csv => {
                // A failure of the sniffer must not remove the full panel.
                // The other metadata is still useful to the user.
                meta.csv = self.csv_meta().ok();
            }
            // A JSON file, an Arrow file and a database hold no footer and no
            // dialect. The panel shows the sizes, the columns and the types
            // only. For a database it also shows the two statements that open
            // the table. Refer to [`database_read_expr`].
            Format::Json | Format::Arrow | Format::DuckDb | Format::Sqlite => {}
        }
        Ok(meta)
    }

    /// Reads the footer facts of a Parquet file: the row count, the row group
    /// count, the sizes, the codecs, the encodings and the writer.
    ///
    /// The caller gives the facts of each column, from
    /// [`Engine::parquet_column_stats`]. The sizes of the whole file are the
    /// sums of those facts, and the encodings of the file are the encodings of
    /// its columns. Two statements over the footer are therefore not necessary.
    fn parquet_meta(&self, columns: &[ColumnFooterStats]) -> Result<ParquetMeta> {
        let list = file_list(&self.source.files);
        let mut m = ParquetMeta::default();

        let row = self.conn.query_row(
            &format!(
                "SELECT coalesce(any_value(created_by), ''), \
                        coalesce(any_value(format_version)::VARCHAR, ''), \
                        coalesce(sum(num_rows), 0)::BIGINT, \
                        coalesce(sum(num_row_groups), 0)::BIGINT \
                 FROM parquet_file_metadata({list})"
            ),
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            },
        )?;
        m.created_by = row.0;
        m.format_version = row.1;
        m.num_rows = row.2.max(0) as u64;
        m.num_row_groups = row.3.max(0) as u64;

        // Each column chunk belongs to one column, so the sizes of the columns
        // add up to the sizes of the file.
        if columns.is_empty() {
            // The statement for the columns failed. Ask for the two sums.
            let sizes = self.conn.query_row(
                &format!(
                    "SELECT coalesce(sum(total_compressed_size), 0)::BIGINT, \
                            coalesce(sum(total_uncompressed_size), 0)::BIGINT \
                     FROM parquet_metadata({list})"
                ),
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )?;
            m.total_compressed = sizes.0.max(0) as u64;
            m.total_uncompressed = sizes.1.max(0) as u64;
        } else {
            m.total_compressed = columns.iter().map(|c| c.compressed).sum();
            m.total_uncompressed = columns.iter().map(|c| c.uncompressed).sum();
        }

        {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT compression, count(*)::BIGINT FROM parquet_metadata({list}) \
                 GROUP BY 1 ORDER BY 2 DESC"
            ))?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let codec: Option<String> = r.get(0)?;
                let n: i64 = r.get(1)?;
                m.compression
                    .push((codec.unwrap_or_else(|| "?".into()), n.max(0) as u64));
            }
        }

        // The field `encodings` of a column holds one name for each encoding of
        // that column, and a slash separates the names. Split the names, so that
        // the panel shows each one time. Each column chunk belongs to one
        // column, so the columns hold every encoding of the file.
        let mut seen: Vec<String> = Vec::new();
        for c in columns {
            for part in c.encodings.split(['/', ',']) {
                let part = part.trim();
                if !part.is_empty() && !seen.iter().any(|s| s == part) {
                    seen.push(part.to_string());
                }
            }
        }
        seen.sort();
        m.encodings = seen;

        {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT coalesce(sum(total_uncompressed_size), 0)::BIGINT \
                 FROM parquet_metadata({list}) GROUP BY file_name, row_group_id \
                 ORDER BY file_name, row_group_id"
            ))?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                m.row_group_bytes.push(r.get::<_, i64>(0)?.max(0) as u64);
            }
        }

        m.kv = self.parquet_kv().unwrap_or_default();
        Ok(m)
    }

    /// Reads the key/value pairs from the Parquet footer.
    fn parquet_kv(&self) -> Result<Vec<(String, String)>> {
        let list = file_list(&self.source.files);
        // The keys and the values have the type BLOB, and the function
        // decode() reads them as UTF-8 text. An embedded schema from pandas or
        // from Arrow can be tens of kilobytes long. Keep the first part only.
        let mut stmt = self.conn.prepare(&format!(
            "SELECT DISTINCT coalesce(try_cast(decode(key) AS VARCHAR), '?'), \
                    substr(coalesce(try_cast(decode(value) AS VARCHAR), '<binary>'), 1, 2000) \
             FROM parquet_kv_metadata({list}) ORDER BY 1"
        ))?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push((r.get::<_, String>(0)?, r.get::<_, String>(1)?));
        }
        Ok(out)
    }

    /// Reads the footer facts of each column of a Parquet file.
    ///
    /// The NULL counts of the row groups add together, but only when each row
    /// group holds one. A writer is free to leave the statistics out, and it can
    /// leave them out of some row groups and not others. The function `sum` skips
    /// a NULL input, so a partial set of counts adds up to a number that looks
    /// correct and is too small.
    ///
    /// The query therefore counts the row groups that hold the statistic and
    /// compares that with the number of row groups. The NULL count is `None`
    /// unless every row group holds one. A count that Peruse does not know is
    /// better than a count that is wrong: the band and the metadata panel show
    /// the type instead, and the column inspector still measures the true count
    /// with a query.
    ///
    /// This function does not combine the minimum and the maximum. The footer
    /// keeps them as text, so a comparison across two row groups compares
    /// `"9"` with `"10"` and gives a wrong result. The column inspector
    /// calculates the true minimum and maximum with a query that keeps the
    /// type of the column.
    fn parquet_column_stats(&self) -> Result<Vec<ColumnFooterStats>> {
        let list = file_list(&self.source.files);
        let mut stmt = self.conn.prepare(&format!(
            "SELECT path_in_schema, \
                    CASE WHEN count(*) = count(stats_null_count) \
                         THEN sum(stats_null_count)::BIGINT END, \
                    coalesce(sum(total_compressed_size), 0)::BIGINT, \
                    coalesce(sum(total_uncompressed_size), 0)::BIGINT, \
                    string_agg(DISTINCT compression, '/'), \
                    string_agg(DISTINCT encodings, '/'), \
                    coalesce(sum(row_group_num_rows), 0)::BIGINT \
             FROM parquet_metadata({list}) GROUP BY 1"
        ))?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(ColumnFooterStats {
                name: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                null_count: r.get::<_, Option<i64>>(1)?.map(|v| v.max(0) as u64),
                min: None,
                max: None,
                compressed: r.get::<_, i64>(2)?.max(0) as u64,
                uncompressed: r.get::<_, i64>(3)?.max(0) as u64,
                compression: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                encodings: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                rows: r.get::<_, i64>(6)?.max(0) as u64,
            });
        }
        Ok(out)
    }

    /// Asks the DuckDB sniffer for the dialect of a CSV file.
    ///
    /// The open operation asks the sniffer already, and it keeps the answer. The
    /// panel therefore waits for nothing. A set of CSV files whose files differ
    /// has no such answer, and this function then asks the sniffer about the
    /// first file of the set.
    fn csv_meta(&self) -> Result<CsvMeta> {
        if let Some(m) = &self.csv_dialect {
            return Ok(m.clone());
        }
        let path = quote_str(&db_path(&self.source.files[0]));
        self.conn
            .query_row(
                &format!(
                    "SELECT coalesce(Delimiter, ''), coalesce(Quote, ''), coalesce(Escape, ''), \
                            coalesce(NewLineDelimiter, ''), coalesce(SkipRows, 0)::BIGINT, \
                            coalesce(HasHeader, false), coalesce(DateFormat, ''), \
                            coalesce(TimestampFormat, ''), coalesce(Prompt, '') \
                     FROM sniff_csv({path})"
                ),
                [],
                |r| {
                    Ok(CsvMeta {
                        delimiter: r.get(0)?,
                        quote: r.get(1)?,
                        escape: r.get(2)?,
                        new_line: r.get(3)?,
                        skip_rows: r.get(4)?,
                        has_header: r.get(5)?,
                        date_format: r.get(6)?,
                        timestamp_format: r.get(7)?,
                        prompt: r.get(8)?,
                    })
                },
            )
            .map_err(Into::into)
    }

    /// Copies a file of text into a table, so that the engine can go directly
    /// to any row.
    ///
    /// Without this table, a jump to row 8,000,000 of a CSV file must parse
    /// each row before it. That cost makes a jump to the end of a large file
    /// too slow to use. A JSON file has the same cost, and the same table
    /// removes it. If the data does not fit in memory, DuckDB writes the
    /// remainder to its temporary directory. The function is then slower, but
    /// it does not fail. The engine does not write to the user's file.
    pub fn materialize(&mut self) -> Result<()> {
        if self.indexed || self.is_seekable() {
            return Ok(());
        }
        self.conn.execute_batch(&format!(
            "CREATE OR REPLACE TABLE {MAT_TABLE} AS SELECT * FROM {};\n\
             CREATE OR REPLACE VIEW src AS SELECT * FROM {MAT_TABLE};",
            self.scan_expr
        ))?;
        // The table keeps the order of the file, so the row id of a row is its
        // position in the file.
        let schema = self.base_schema.clone();
        self.define_order_view(MAT_TABLE, Some("rowid"), &schema);
        self.indexed = true;
        Ok(())
    }

    /// Gives `true` when the engine can go directly to any row.
    ///
    /// A Parquet file and an Arrow file hold their rows in blocks, and each
    /// block has its own count. The reader can therefore go past a block that
    /// the query does not need. A file of text has no such structure, so the
    /// reader must read each row in front of the row that it needs. Such a
    /// file gives direct access after the engine indexes it.
    ///
    /// A table of a database is in blocks already, and the database holds the
    /// count of the rows. An index of it would copy the table for nothing, so
    /// the key `I` and the index at open must not run for a database.
    pub fn is_seekable(&self) -> bool {
        matches!(
            self.source.format,
            Format::Parquet | Format::Arrow | Format::DuckDb
        ) || self.indexed
    }

    /// Measures the file, so that [`crate::ddl`] can write a `CREATE TABLE`
    /// statement for another database.
    ///
    /// The function makes two queries at the most:
    ///
    /// 1. One query that measures each column. It holds four aggregates for
    ///    each column, and it reads the file one time.
    /// 2. One query that looks for a key of two columns, and only when no
    ///    single column is unique.
    ///
    /// The count of the different values is close, and not exact.
    /// `approx_count_distinct` reads the file one time and uses little
    /// memory. An exact count of each column of a large file needs much more
    /// of both. The function counts the key exactly at the end, because a key
    /// that is wrong is worse than a key that arrives slowly.
    pub fn profile(&self, view: &View, table: &str) -> Result<TableProfile> {
        let schema = self.describe(view)?;
        let rows = self.count(view)?;
        if schema.is_empty() {
            return Ok(TableProfile {
                table: table.to_string(),
                rows,
                columns: Vec::new(),
                key: Vec::new(),
                key_is_exact: true,
            });
        }

        let mut parts: Vec<String> = Vec::new();
        for c in &schema.columns {
            let id = quote_ident(&c.name);
            parts.push(format!("count({id})"));
            parts.push(format!("approx_count_distinct({id})"));
            // The length has a meaning for a column of text only. A cast of
            // a large column of numbers would cost time and give nothing.
            if matches!(c.kind, CellKind::Text | CellKind::Nested) {
                parts.push(format!("max(length(CAST({id} AS VARCHAR)))"));
            } else {
                parts.push("NULL".to_string());
            }
        }
        let sql = format!(
            "SELECT {} {}",
            parts.join(", "),
            view.scan_from()
        );

        let mut columns: Vec<ColumnProfile> = Vec::new();
        self.conn.query_row(&sql, [], |r| {
            for (i, c) in schema.columns.iter().enumerate() {
                let present = r.get::<_, Value>(i * 3).ok().and_then(|v| to_u64(&v)).unwrap_or(0);
                let distinct = r
                    .get::<_, Value>(i * 3 + 1)
                    .ok()
                    .and_then(|v| to_u64(&v))
                    .unwrap_or(0);
                let max_len = r.get::<_, Value>(i * 3 + 2).ok().and_then(|v| to_u64(&v));
                columns.push(ColumnProfile {
                    name: c.name.clone(),
                    sql_type: c.sql_type.clone(),
                    kind: c.kind,
                    nulls: rows.saturating_sub(present),
                    // The count is close. It can give one more value than
                    // the file holds, and a count above the number of rows
                    // would confuse the reader.
                    distinct: distinct.min(rows),
                    max_len,
                });
            }
            Ok(())
        })?;

        let (key, key_is_exact) = self.find_key(view, &schema, &columns, rows)?;
        Ok(TableProfile {
            table: table.to_string(),
            rows,
            columns,
            key,
            key_is_exact,
        })
    }

    /// Looks for a group of columns that is unique over each row.
    ///
    /// The function tries one column first. If no column is unique, it tries
    /// each pair of the columns that come nearest to unique. A key of three
    /// columns or more is rare, and the search for one costs much more, so
    /// the function stops at two.
    fn find_key(
        &self,
        view: &View,
        schema: &Schema,
        cols: &[ColumnProfile],
        rows: u64,
    ) -> Result<(Vec<usize>, bool)> {
        // A file with no row has no key to find.
        if rows == 0 {
            return Ok((Vec::new(), true));
        }
        let usable = |i: usize| -> bool {
            // A key holds no NULL, and no value that the database cannot
            // compare in an index. A measure is also not a key: a price or a
            // count can be unique by accident, and it is still the wrong
            // column to identify a row by.
            cols[i].nulls == 0
                && !matches!(cols[i].kind, CellKind::Binary | CellKind::Nested)
                && !crate::ddl::is_measure(&cols[i].sql_type)
        };

        // Try the columns that look like a key first, and then the columns
        // from the left. Each true key holds one different value for each
        // row, so the count of the values cannot put one candidate in front
        // of another. The name and the position can.
        let mut singles: Vec<usize> = (0..cols.len()).filter(|i| usable(*i)).collect();
        singles.sort_by_key(|i| (!crate::ddl::is_key_name(&cols[*i].name), *i));

        // The count of the values is close, so test each candidate exactly
        // before Peruse writes it into a statement.
        let mut tried = 0;
        for &i in &singles {
            // A column that is far from unique cannot become unique.
            if cols[i].distinct * 100 < rows * 99 {
                continue;
            }
            if self.exact_distinct(view, &[&schema.columns[i].name])? == rows {
                return Ok((vec![i], true));
            }
            tried += 1;
            if tried >= 4 {
                break;
            }
        }

        // Two columns. A pair is unique only when its two columns hold many
        // values between them, so the columns with the most values are the
        // candidates here. One query measures each pair, so the file is read
        // one time and not one time for each pair.
        singles.sort_by_key(|i| std::cmp::Reverse(cols[*i].distinct));
        let cand: Vec<usize> = singles.into_iter().take(6).collect();
        if cand.len() < 2 {
            return Ok((Vec::new(), true));
        }
        let pairs: Vec<(usize, usize)> = (0..cand.len())
            .flat_map(|a| (a + 1..cand.len()).map(move |b| (a, b)))
            .map(|(a, b)| (cand[a], cand[b]))
            .collect();
        let parts: Vec<String> = pairs
            .iter()
            .map(|(a, b)| {
                // Join the two values with a character that no value holds,
                // so that the pair ("ab", "c") and the pair ("a", "bc") do
                // not look the same.
                format!(
                    "approx_count_distinct(concat_ws(chr(31), CAST({} AS VARCHAR), CAST({} AS VARCHAR)))",
                    quote_ident(&schema.columns[*a].name),
                    quote_ident(&schema.columns[*b].name)
                )
            })
            .collect();
        let sql = format!(
            "SELECT {} {}",
            parts.join(", "),
            view.scan_from()
        );
        let mut best: Option<(usize, usize)> = None;
        let mut best_n = 0u64;
        self.conn.query_row(&sql, [], |r| {
            for (i, pair) in pairs.iter().enumerate() {
                let n = r.get::<_, Value>(i).ok().and_then(|v| to_u64(&v)).unwrap_or(0);
                if n > best_n {
                    best_n = n;
                    best = Some(*pair);
                }
            }
            Ok(())
        })?;

        // The count is close, so a pair that is truly unique can come back a
        // little below the number of rows. Test the best pair exactly.
        if let Some((a, b)) = best
            && best_n * 100 >= rows * 99
        {
            let names = [
                schema.columns[a].name.as_str(),
                schema.columns[b].name.as_str(),
            ];
            if self.exact_distinct(view, &names)? == rows {
                return Ok((vec![a, b], true));
            }
        }
        Ok((Vec::new(), true))
    }

    /// Counts the different values of one group of columns, exactly.
    fn exact_distinct(&self, view: &View, names: &[&str]) -> Result<u64> {
        let list: Vec<String> = names.iter().map(|n| quote_ident(n)).collect();
        let sql = format!(
            "SELECT count(*) FROM (SELECT DISTINCT {} {})",
            list.join(", "),
            view.scan_from()
        );
        let n: i64 = self.conn.query_row(&sql, [], |r| r.get(0))?;
        Ok(n.max(0) as u64)
    }

    /// Gives the `read_parquet` call or `read_csv` call that reads this file.
    ///
    /// The metadata panel shows this text. The user can copy the text into a
    /// script and get the same rows outside Peruse.
    ///
    /// For a file of text, the call that Peruse runs also names the dialect and
    /// every column, so that DuckDB does not examine the file again. That text
    /// is too long for a panel. This function therefore gives the short form,
    /// which finds the same columns and reads the same rows.
    ///
    /// A database has no such call. It gives the ATTACH statement and the
    /// qualified name of the table instead. Refer to [`database_read_expr`].
    pub fn read_expr(&self) -> &str {
        &self.read_expr
    }
}

/// Applies the options to the connection before the engine reads any data.
fn configure(conn: &Connection, opts: &OpenOptions, tmp: &Path) -> Result<()> {
    let threads = opts
        .threads
        .map(|n| n.max(1))
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
        });
    // The two extension options are necessary for the read-only promise.
    //
    // The bundled DuckDB build sets `autoinstall` and `autoload` to true. A
    // statement that names an `https://` or `s3://` path is a legal read, and
    // the guard in `crate::sql_guard` correctly accepts it. DuckDB then
    // downloads the `httpfs` extension, writes about 28 MB into the home
    // directory of the user, loads that machine code, and sends a request to
    // the network. Peruse must not do any of these three things.
    //
    // With the two options set to false, the same statement stops with the
    // message "Missing Extension Error", and DuckDB downloads nothing.
    let mut setup = format!(
        "SET autoinstall_known_extensions = false;\n\
         SET autoload_known_extensions = false;\n\
         SET threads TO {threads};\n\
         SET enable_progress_bar = false;\n\
         SET preserve_insertion_order = true;\n\
         SET temp_directory = {};\n",
        quote_str(&db_path(tmp))
    );
    if let Some(limit) = &opts.memory_limit {
        setup.push_str(&format!("SET memory_limit = {};\n", quote_str(limit)));
    }
    conn.execute_batch(&setup).context("configuring DuckDB")?;

    // DuckDB reads the footer of a Parquet file for each statement. With this
    // cache it reads the footer one time and keeps the result. A page request
    // then costs 8 milliseconds and not 12, and a count costs 1 and not 2.
    //
    // The cache is safe for a file that changes on the disk. DuckDB keeps the
    // size and the time of the last change with the footer, and it reads the
    // footer again when either one changes.
    //
    // The setting arrived in a later version of DuckDB than the oldest one that
    // Peruse builds against. A build without it must still open a file, so a
    // failure here is not an error.
    let _ = conn.execute_batch("SET parquet_metadata_cache = true;");

    // A sorted page and a deep page of a filtered view read the rows in two
    // steps when this setting permits it: first the sort column or the filter
    // column alone, and then the other columns of the page rows only. DuckDB
    // does that for a page of 50 rows at the most, and the grid asks for some
    // hundred rows at a time. A sorted window of 550 rows over 10 million rows
    // of Parquet then costs 35 ms and not 104, and a window deep in a filtered
    // view costs 82 ms and not 190. Refer to [`LATE_MATERIALIZATION_ROWS`].
    //
    // The setting is not in each version of DuckDB, so a failure here is not
    // an error.
    let _ = conn.execute_batch(&format!(
        "SET late_materialization_max_rows = {LATE_MATERIALIZATION_ROWS};"
    ));
    Ok(())
}

/// The settings that the settings page of Peruse changes while the engine runs.
///
/// After [`lock_down`], DuckDB refuses a change to each other setting. Refer to
/// [`Engine::apply_settings`].
const ALLOWED_CONFIGS: &str = "['threads', 'memory_limit']";

/// Converts a relative local path to an absolute path so `allowed_paths`
/// never holds an ambiguous relative filename.
fn absolutize_path(p: &Path) -> PathBuf {
    if p.is_absolute() {
        return p.to_path_buf();
    }
    if let Ok(abs) = std::fs::canonicalize(p) {
        return abs;
    }
    std::path::absolute(p)
        .or_else(|_| std::env::current_dir().map(|cwd| cwd.join(p)))
        .unwrap_or_else(|_| p.to_path_buf())
}

/// Gives the files that DuckDB can read for a source: each file, and the
/// write-ahead log of a database.
///
/// DuckDB looks for the log of a database when it attaches the database, also
/// when the log does not exist, so the path must be in the list in both cases.
/// The attach is read-only, so DuckDB reads the log and never makes it.
fn allowed_files(files: &[PathBuf], database: bool) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(files.len() * 2);
    for f in files {
        let abs = absolutize_path(f);
        if database {
            out.push(abs.clone());
            out.push(PathBuf::from(format!("{}.wal", abs.to_string_lossy())));
        } else {
            out.push(abs);
        }
    }
    out
}

/// Opens a read-only handle on each source file on a local disk, for the whole
/// session.
///
/// This is Layer D of the read-only promise, on Windows only. Each handle is
/// open with the share mode `FILE_SHARE_READ`, with no `FILE_SHARE_WRITE` and
/// no `FILE_SHARE_DELETE`. While Peruse holds it, another program can read the
/// file but cannot write it or delete it, so the data cannot change under
/// Peruse. The caller keeps the handles in the engine, and they close when the
/// engine closes: at the end of the session, or when the user opens another
/// file.
///
/// The function never locks a file on a network drive, because a coworker must
/// still write the file. It uses the same test as the local copies, through
/// `probe`. A file that it cannot open read-only, such as a log that DuckDB
/// holds, is left out, because the lock is a safety net and not a necessity.
///
/// On Linux and macOS there is no equivalent of this share mode: a handle there
/// does not stop another program from writing the file. The function gives an
/// empty list, and the promise rests on the other layers. Refer to
/// `docs/read-only-guard.md`.
#[cfg(windows)]
fn read_only_locks(files: &[PathBuf], database: bool, probe: &dyn crate::remote::Probe) -> Vec<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_SHARE_READ only. No FILE_SHARE_WRITE (0x2), no FILE_SHARE_DELETE (0x4).
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    let mut out = Vec::new();
    for f in allowed_files(files, database) {
        if !f.is_file() || probe.is_remote(&f) {
            continue;
        }
        let mut o = std::fs::OpenOptions::new();
        o.read(true).share_mode(FILE_SHARE_READ);
        if let Ok(h) = o.open(&f) {
            out.push(h);
        }
    }
    out
}

/// The other systems have no share mode that stops a write. Refer to the
/// Windows form of this function and to `docs/read-only-guard.md`.
#[cfg(not(windows))]
fn read_only_locks(
    _files: &[PathBuf],
    _database: bool,
    _probe: &dyn crate::remote::Probe,
) -> Vec<std::fs::File> {
    Vec::new()
}

/// Layer A defense-in-depth at the engine boundary: validates both
/// user-supplied SQL fields of a [`View`] before building or running queries.
fn guard_view(view: &View) -> Result<()> {
    if let Base::Sql(sql) = &view.base {
        crate::sql_guard::ensure_read_only(sql)?;
    }
    if let Some(filter) = &view.filter {
        crate::sql_guard::ensure_safe_predicate(filter)?;
    }
    Ok(())
}

/// Locks the connection, so that it can read the source files and nothing else.
///
/// This is the layer of the read-only promise that does not depend on the words
/// of a statement. Refer to `docs/read-only-guard.md`. The function sets, in
/// this order:
///
/// 1. `allowed_paths`: the source files, and the log of a database.
/// 2. `allowed_directories`: the temporary directory of this engine, where
///    DuckDB puts the rows of a large sort.
/// 3. `allowed_configs`: the two settings of the settings page.
/// 4. `enable_external_access = false`. DuckDB then refuses each file outside
///    the two lists above, for a read and for a write. It also refuses each
///    function that writes a file of its own, such as a log or a profile, and
///    each `ATTACH` of a second database.
/// 5. `lock_configuration = true`. No statement can then change a setting
///    that is not in the list of step 3, so no statement can undo steps 1 to 4.
///
/// The function `glob()` stops after this lock, so the caller must find the
/// files first.
fn lock_down(conn: &Connection, files: &[PathBuf], database: bool, tmp: &Path) -> Result<()> {
    let paths: Vec<String> = allowed_files(files, database)
        .iter()
        .map(|f| quote_str(&db_path(f)))
        .collect();
    let mut dir = db_path(tmp);
    if !dir.ends_with('/') {
        dir.push('/');
    }
    let sql = format!(
        "SET allowed_paths = [{}];\n\
         SET allowed_directories = [{}];\n\
         SET allowed_configs = {ALLOWED_CONFIGS};\n\
         SET enable_external_access = false;\n\
         SET lock_configuration = true;\n",
        paths.join(", "),
        quote_str(&dir)
    );
    conn.execute_batch(&sql)
        .context("locking DuckDB to the files that Peruse reads")
}

/// Gives `true` when a message from DuckDB says that the lock of [`lock_down`]
/// refused a file or a setting.
fn refused_by_the_lock(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("disabled by configuration")
        || m.contains("enable_external_access")
        || m.contains("cannot access file")
        || m.contains("cannot access directory")
        || m.contains("configuration has been locked")
        || m.contains("lock_configuration")
}

/// Turns a refusal of the lock into a message that says what Peruse allows.
///
/// A statement in the SQL prompt or in `--query` can read the source, and the
/// tables of an open database. It cannot read another file, because Peruse
/// locks DuckDB to the files that the user opened. The words of DuckDB alone
/// name a setting that the user never wrote.
fn explain_lock(e: anyhow::Error) -> anyhow::Error {
    let text = format!("{e:#}");
    if !refused_by_the_lock(&text) {
        return e;
    }
    anyhow::anyhow!(
        "Peruse reads only the file that you opened, as the view `src`. \
         A query cannot read, write or attach any other file, and it cannot \
         change a setting of DuckDB. To read a second file, open it with \
         Peruse, or name it in the glob that you open.\n\
         DuckDB said: {}",
        first_lines(&text, 2)
    )
}

/// Marker file written inside each Peruse engine temporary directory.
///
/// Cleanup only removes directories that hold this marker as a regular
/// non-symlink file, so an unrelated directory or a link planted under the
/// temporary parent is never deleted.
const TEMP_MARKER: &str = ".peruse-temp";

/// Gives `true` when `parent` is a real directory owned by the current user
/// (on Unix) and not a symbolic link or junction.
fn is_safe_temp_parent(parent: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(parent) else {
        return false;
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        if meta.uid() != unsafe { libc::geteuid() } {
            return false;
        }
    }
    true
}

/// Gives `true` when `dir` is a real directory directly below `parent` that
/// holds [`TEMP_MARKER`] as a regular non-symlink file.
fn is_peruse_temp_dir(parent: &Path, dir: &Path) -> bool {
    if dir.parent() != Some(parent) || !crate::cache::is_real_dir(dir) {
        return false;
    }
    std::fs::symlink_metadata(dir.join(TEMP_MARKER))
        .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
}

/// Removes one marked Peruse temporary directory without following links.
fn remove_marked_temp_dir(dir: &Path) {
    if !crate::cache::is_real_dir(dir) {
        return;
    }
    let has_marker = std::fs::symlink_metadata(dir.join(TEMP_MARKER))
        .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink());
    if !has_marker {
        return;
    }
    let _ = crate::cache::remove_tree_no_follow(dir);
    let _ = std::fs::remove_dir(dir);
}

/// Maximum attempts to create a unique engine temporary directory.
const MAX_TEMP_DIR_ATTEMPTS: usize = 256;

/// Owns the temporary directory of one engine and removes it when dropped.
struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new() -> Result<Self> {
        Ok(Self(temp_dir_for_engine()?))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        remove_marked_temp_dir(&self.0);
    }
}

/// Creates one new private directory, failing with `AlreadyExists` if any
/// entry exists at `path`.
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::DirBuilder::new().create(path)
    }
}

/// Exclusively creates a fresh temporary directory under `parent` and marks it
/// with [`TEMP_MARKER`] using `create_new(true)`.
fn create_temp_dir_under(
    parent: &Path,
    prefix: &str,
    counter: &std::sync::atomic::AtomicU64,
) -> Result<PathBuf> {
    use std::io::Write;
    use std::sync::atomic::Ordering;

    for _ in 0..MAX_TEMP_DIR_ATTEMPTS {
        let n = counter.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("{prefix}{n}"));
        match create_private_dir(&dir) {
            Ok(()) => {
                let marker = dir.join(TEMP_MARKER);
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&marker)
                    .map_err(|e| {
                        let _ = std::fs::remove_dir(&dir);
                        anyhow::Error::new(e)
                            .context(format!("creating temporary marker {}", marker.display()))
                    })?;
                if let Err(e) = f.write_all(b"peruse engine temporary directory\n") {
                    drop(f);
                    let _ = std::fs::remove_file(&marker);
                    let _ = std::fs::remove_dir(&dir);
                    return Err(e)
                        .with_context(|| format!("writing temporary marker {}", marker.display()));
                }
                return Ok(dir);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("creating temporary directory {}", dir.display()));
            }
        }
    }
    bail!(
        "could not create a unique temporary directory under {}",
        parent.display()
    )
}

/// Gives a temporary directory that belongs to one engine only.
///
/// DuckDB names its temporary files with a counter that starts at zero in each
/// database, such as `duckdb_temp_storage_S256K-0.tmp`. Two engines that share
/// one directory therefore write their blocks into the same files, and each one
/// reads the data of the other: the result is wrong rows, or a crash. When an
/// engine closes, DuckDB also deletes each `duckdb_temp_` file in the
/// directory, and the files of the other engine go with them. Two Peruse
/// windows on two large files are enough to cause this.
///
/// Each engine therefore gets a directory of its own below a user-owned
/// temporary parent, marked with [`TEMP_MARKER`]. A process that stops before
/// the engine closes leaves its directory, with each block in it. The first
/// engine of each process therefore removes each marked directory of a process
/// that is not alive. Refer to [`remove_dirs_of_ended_engines`].
fn temp_dir_for_engine() -> Result<PathBuf> {
    use std::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    static CLEAN: std::sync::Once = std::sync::Once::new();
    let parent = crate::dirs::cache_dir()
        .map(|d| d.join("temp"))
        .unwrap_or_else(|| std::env::temp_dir().join("peruse"));
    if std::fs::symlink_metadata(&parent).is_err() {
        let parent_ok = parent
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .is_none_or(|p| {
                match std::fs::symlink_metadata(p) {
                    Ok(m) => m.is_dir() && !m.file_type().is_symlink(),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                    Err(_) => false,
                }
            });
        if parent_ok {
            let mut b = std::fs::DirBuilder::new();
            b.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                b.mode(0o700);
            }
            let _ = b.create(&parent);
        }
    }
    let pid = std::process::id();
    if is_safe_temp_parent(&parent) {
        CLEAN.call_once(|| {
            remove_dirs_of_ended_engines(&parent, pid, process_alive);
        });
        create_temp_dir_under(&parent, &format!("{pid}-"), &NEXT)
    } else {
        // Untrusted parent (for example a link or a directory owned by another
        // user): never clean inside it and never create a subdirectory there.
        let fallback = std::env::temp_dir();
        if !crate::cache::is_real_dir(&fallback) {
            bail!(
                "temporary directory {} is a link or not a directory",
                fallback.display()
            );
        }
        create_temp_dir_under(&fallback, &format!("peruse-{pid}-"), &NEXT)
    }
}

/// Removes each directory `<pid>-<n>` below `parent` that no live engine uses.
///
/// The function runs before the first engine of this process gets its
/// directory, so a directory with the number `me` is from an earlier process
/// that had the same number. A directory of a live process stays: its engine
/// can need each block in it. A directory without [`TEMP_MARKER`], a link, or
/// an entry under an untrusted `parent` stays untouched.
fn remove_dirs_of_ended_engines(parent: &Path, me: u32, alive: impl Fn(u32) -> bool) {
    if !is_safe_temp_parent(parent) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((pid, n)) = name.to_str().and_then(|s| s.split_once('-')) else {
            continue;
        };
        let (Ok(pid), Ok(_)) = (pid.parse::<u32>(), n.parse::<u64>()) else {
            continue;
        };
        let path = entry.path();
        if (pid == me || !alive(pid)) && is_peruse_temp_dir(parent, &path) {
            let _ = crate::cache::remove_tree_no_follow(&path);
            let _ = std::fs::remove_dir(&path);
        }
    }
}

/// Gives `true` when a process with the number `pid` runs now.
fn process_alive(pid: u32) -> bool {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    let pid = Pid::from_u32(pid);
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing(),
    );
    sys.process(pid).is_some()
}

/// Expands a glob pattern, or accepts a path to one file.
///
/// This function calls the DuckDB function `glob()`. The set of files
/// therefore agrees with the set that `read_parquet` reads from the same
/// pattern.
fn resolve_files(conn: &Connection, input: &str) -> Result<Vec<PathBuf>> {
    let literal = PathBuf::from(input);
    // Check for a real file first, so a file name with brackets such as
    // `report[1].csv` opens directly instead of running as a glob pattern.
    if literal.is_file() {
        return Ok(vec![absolutize_path(&literal)]);
    }
    if !source::looks_like_glob(input) {
        if literal.is_dir() {
            bail!(
                "{input:?} is a directory — point at a file, or use a glob like {input}/*.parquet"
            );
        }
        bail!("{input:?} not found");
    }

    let pattern = db_path(Path::new(input));
    let mut stmt = conn.prepare("SELECT file FROM glob(?)")?;
    let mut rows = stmt.query([&pattern])?;
    let mut files = Vec::new();
    while let Some(r) = rows.next()? {
        let p = PathBuf::from(r.get::<_, String>(0)?);
        if p.is_file() {
            files.push(absolutize_path(&p));
        }
    }
    files.sort();
    Ok(files)
}

/// Reads the tables and the views of a DuckDB database file.
///
/// The function attaches the file on a connection of its own, for reading only,
/// and it closes that connection when it gives the answer. The table picker of
/// the user interface calls it before the engine opens the file, in the same way
/// as the chooser of files reads a directory.
///
/// A file that a newer DuckDB wrote gives an error here, in front of the
/// terminal. Refer to [`attach_database`].
///
/// The options are the options of the open that follows. Without them, this
/// connection would take 80 percent of the memory of the machine and one thread
/// for each processor, which is what `--memory-limit` and `--threads` exist to
/// stop.
pub fn database_tables(path: &Path, opts: &OpenOptions) -> Result<Vec<DbTable>> {
    let abs = absolutize_path(path);
    let tmp = TempDirGuard::new()?;
    let conn = Connection::open_in_memory().context("starting DuckDB")?;
    configure(&conn, opts, tmp.path())?;
    lock_down(&conn, std::slice::from_ref(&abs), true, tmp.path())?;
    let label = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    let src = Source {
        input: path.to_string_lossy().into_owned(),
        label,
        format: Format::DuckDb,
        files: vec![abs],
        bytes: 0,
        delimiter: None,
        compressed: false,
        table: None,
        local_copy: None,
    };
    attach_database(&conn, &src)?;
    read_tables(&conn).with_context(|| format!("reading the tables of {}", src.label))
}

/// Attaches a database file, for reading only.
///
/// The statement is `ATTACH '<path>' AS "__peruse_db" (READ_ONLY)`. It goes
/// straight to the connection, and it is not a statement of the user, so
/// [`crate::sql_guard`] never sees it. That guard must keep refusing an ATTACH
/// that a user types.
fn attach_database(conn: &Connection, src: &Source) -> Result<()> {
    let sql = format!(
        "ATTACH {} AS {} (READ_ONLY)",
        quote_str(&db_path(&src.files[0])),
        quote_ident(DB_ALIAS)
    );
    conn.execute_batch(&sql)
        .map_err(|e| anyhow::anyhow!("{}", attach_message(&src.label, &e.to_string())))
}

/// Writes the message for a database that Peruse cannot attach.
///
/// A database that a newer DuckDB wrote has a storage version that this build
/// cannot read. The words of DuckDB name that version and say nothing about
/// Peruse, so a user would not know what to do. This function says which
/// program needs the change, and it keeps the words of DuckDB below, because
/// those words hold the version and the path.
fn attach_message(label: &str, duck: &str) -> String {
    // A file of an older storage version also fails to attach, and a newer
    // Peruse would not read it either. The words of DuckDB then stand alone.
    let newer = !duck.contains("older version")
        && (duck.contains("newer version")
            || duck.contains("storage version")
            || duck.contains("not compatible"));
    if !newer {
        return format!("{label}: Peruse cannot attach this database.\n{duck}");
    }
    match storage_version(duck) {
        Some(v) => format!(
            "{label}: this database needs a newer Peruse. \
             DuckDB reports storage version {v}, and this build reads an older one.\n{duck}"
        ),
        None => format!(
            "{label}: this database needs a newer Peruse. \
             A newer DuckDB wrote the file.\n{duck}"
        ),
    }
}

/// Finds the storage version that a message from DuckDB names.
///
/// The message holds a sentence such as "Trying to read a database file with
/// version number 64". The words `version number` name the version of the file,
/// so the function looks for them first. The message also holds the path of the
/// file, and a directory can carry the word `version` with a number after it.
/// The function then looks in a short part of the message only, so that a number
/// far away cannot arrive here. The caller keeps the words of DuckDB, so nothing
/// is lost when the function finds no number.
fn storage_version(duck: &str) -> Option<String> {
    let lower = duck.to_ascii_lowercase();
    let at = match lower.find("version number") {
        Some(i) => i + "version number".len(),
        None => lower.find("version")? + "version".len(),
    };
    let window: String = lower[at..].chars().take(40).collect();
    let digits: String = window
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    (!digits.is_empty()).then_some(digits)
}

/// Checks the SQL of each view and each macro of the attached database, before
/// Peruse reads any of them.
///
/// This is Layer B of the read-only promise. A hostile `.duckdb` file can hold
/// a view whose query, or a macro whose body, calls a function that writes a
/// file. DuckDB runs that SQL when Peruse reads the object. The function checks
/// the stored text with [`crate::sql_guard`] first, so a failing object never
/// runs. A database with such an object does not open, and the message names
/// the object.
///
/// The function checks every view and macro, not only the one that the grid
/// shows, because a statement in the SQL prompt can name any of them.
fn check_stored_objects(conn: &Connection, label: &str) -> Result<()> {
    let alias = quote_str(DB_ALIAS);
    // The tables. A table can hold a virtual or stored generated column (or a
    // default or check expression) whose SQL runs when Peruse reads the table.
    let sql = format!(
        "SELECT table_name, sql FROM duckdb_tables() \
         WHERE database_name = {alias} AND NOT internal"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let name: String = r.get(0)?;
        let text: Option<String> = r.get(1)?;
        let Some(text) = text.filter(|s| !s.trim().is_empty()) else {
            bail!(
                "{label}: the table {name:?} in this database has no inspectable \
                 definition, so Peruse does not open the database."
            );
        };
        if let Err(e) = crate::sql_guard::ensure_table_ddl_read_only(&text) {
            bail!(stored_object_message(label, "table", &name, &e));
        }
    }
    drop(rows);
    drop(stmt);

    // Column expressions exposed via `duckdb_columns()` (defaults and
    // generated expressions).
    let sql = format!(
        "SELECT table_name, column_name, column_default FROM duckdb_columns() \
         WHERE database_name = {alias} AND NOT internal AND column_default IS NOT NULL"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let table: String = r.get(0)?;
        let col: String = r.get(1)?;
        let expr: String = r.get(2)?;
        if !expr.trim().is_empty()
            && let Err(e) = crate::sql_guard::ensure_column_expr_read_only(&expr)
        {
            let target = format!("{table}.{col}");
            bail!(stored_object_message(label, "column", &target, &e));
        }
    }
    drop(rows);
    drop(stmt);

    // The views. The column `sql` holds a `CREATE VIEW ... AS <query>`. Refuse
    // a view with NULL or empty `sql` rather than skipping it silently.
    let sql = format!(
        "SELECT view_name, sql FROM duckdb_views() \
         WHERE database_name = {alias} AND NOT internal"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let name: String = r.get(0)?;
        let text: Option<String> = r.get(1)?;
        let Some(text) = text.filter(|s| !s.trim().is_empty()) else {
            bail!(
                "{label}: the view {name:?} in this database has no inspectable \
                 definition, so Peruse does not open the database."
            );
        };
        if let Err(e) = crate::sql_guard::ensure_view_body_read_only(&text) {
            bail!(stored_object_message(label, "view", &name, &e));
        }
    }
    drop(rows);
    drop(stmt);

    // The macros. DuckDB's `duckdb_functions()` catalog does not expose macro
    // `default_parameters`, so a parameterized macro can hide arbitrary SQL
    // (such as `enable_logging(...)`) inside a default parameter expression.
    // Refuse any user-defined macro or table macro that takes parameters; for
    // 0-parameter macros, inspect `macro_definition` with the guard.
    let sql = format!(
        "SELECT function_name, macro_definition, coalesce(len(parameters), 0)::BIGINT \
         FROM duckdb_functions() \
         WHERE database_name = {alias} \
           AND (function_type IN ('macro', 'table_macro') OR macro_definition IS NOT NULL) \
           AND NOT internal"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let name: String = r.get(0)?;
        let text: Option<String> = r.get(1)?;
        let param_count: i64 = r.get(2)?;
        if param_count > 0 {
            bail!(
                "{label}: the macro {name:?} in this database takes parameters, and \
                 DuckDB's catalog does not expose macro parameter defaults, so Peruse \
                 cannot verify it is read-only and does not open the database."
            );
        }
        let Some(text) = text.filter(|s| !s.trim().is_empty()) else {
            bail!(
                "{label}: the macro {name:?} in this database has no inspectable \
                 definition, so Peruse does not open the database."
            );
        };
        if let Err(e) = crate::sql_guard::ensure_macro_body_read_only(&text) {
            bail!(stored_object_message(label, "macro", &name, &e));
        }
    }
    Ok(())
}

/// Writes the message for a view or a macro that the guard refuses.
fn stored_object_message(
    label: &str,
    kind: &str,
    name: &str,
    e: &crate::sql_guard::GuardError,
) -> String {
    format!(
        "{label}: the {kind} {name:?} in this database is not read-only ({e}), \
         so Peruse does not open the database. A viewer must not run SQL that \
         changes the data, and a database can hide such SQL in a {kind}."
    )
}

/// Reads the tables and the views of the attached database.
///
/// The field `estimated_size` is the number of rows that the catalog holds
/// already, so the list costs no scan of the data. A list of views has no such
/// number, and a view therefore shows none. Peruse must not run `count(*)` over
/// each table of a database to fill a list.
fn read_tables(conn: &Connection) -> Result<Vec<DbTable>> {
    let alias = quote_str(DB_ALIAS);
    let sql = format!(
        "SELECT schema_name, table_name, false, estimated_size::BIGINT \
         FROM duckdb_tables() WHERE database_name = {alias} AND NOT internal \
         UNION ALL \
         SELECT schema_name, view_name, true, NULL::BIGINT \
         FROM duckdb_views() WHERE database_name = {alias} AND NOT internal \
         ORDER BY 3, 1, 2"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        out.push(DbTable {
            schema: r.get(0)?,
            name: r.get(1)?,
            is_view: r.get(2)?,
            rows: r.get::<_, Option<i64>>(3)?.map(|n| n.max(0) as u64),
        });
    }
    Ok(out)
}

/// Chooses the table that the view `src` reads.
///
/// The rules are:
///
/// * The name that the caller gives wins. A name that two schemas both hold is
///   not an answer, and the message then asks for the schema.
/// * A database with one table opens that table.
/// * A database with many tables needs a name. The user interface asks the user
///   with a picker, and a call with no terminal gets this message.
fn choose_table(src: &Source, tables: &[DbTable], want: Option<&str>) -> Result<DbTable> {
    if tables.is_empty() {
        bail!(
            "{}: this database holds no table and no view, so Peruse has nothing to show.",
            src.label
        );
    }
    if let Some(want) = want.map(str::trim).filter(|w| !w.is_empty()) {
        let hits: Vec<&DbTable> = tables.iter().filter(|t| t.is_named(want)).collect();
        return match hits.as_slice() {
            [one] => Ok((*one).clone()),
            [] => bail!(
                "{}: this database holds no table {want:?}.\n{}",
                src.label,
                table_list(tables)
            ),
            many => bail!(
                "{}: {} schemas hold a table {want:?}. Name the schema too, as {}.\n{}",
                src.label,
                many.len(),
                many[0].label(),
                table_list(tables)
            ),
        };
    }
    if let [one] = tables {
        return Ok(one.clone());
    }
    bail!(
        "{}: this database holds {}. Name one with --table, for example:\n  \
         peruse {} --table {}\n{}",
        src.label,
        how_many(tables),
        src.input,
        tables[0].name,
        table_list(tables)
    )
}

/// Writes how many tables and views a database holds, such as
/// `2 tables and 1 view`.
fn how_many(tables: &[DbTable]) -> String {
    let views = tables.iter().filter(|t| t.is_view).count();
    let plain = tables.len() - views;
    let part = |n: usize, word: &str| {
        if n == 1 {
            format!("{n} {word}")
        } else {
            format!("{n} {word}s")
        }
    };
    match (plain, views) {
        (p, 0) => part(p, "table"),
        (0, v) => part(v, "view"),
        (p, v) => format!("{} and {}", part(p, "table"), part(v, "view")),
    }
}

/// Writes the names of the tables for a message.
fn table_list(tables: &[DbTable]) -> String {
    let mut names: Vec<String> = tables
        .iter()
        .take(NAMES_IN_MESSAGE)
        .map(|t| {
            if t.is_view {
                format!("{} (view)", t.label())
            } else {
                t.label()
            }
        })
        .collect();
    if tables.len() > names.len() {
        names.push(format!("and {} more", tables.len() - names.len()));
    }
    format!("tables: {}", names.join(", "))
}

/// Writes the text that the metadata panel shows for a database.
///
/// The panel shows what Peruse reads, and the user copies that text into
/// another program. For a database the text is therefore the two statements
/// that open the table. It names the true alias, so the same name also works in
/// the SQL prompt of Peruse, where a statement can read a second table of the
/// database.
///
/// The text stays short. A read expression of some kilobytes costs real time at
/// each frame, because the panel measures it again for each redraw.
fn database_read_expr(src: &Source, table: &DbTable) -> String {
    format!(
        "ATTACH {} AS {} (READ_ONLY); FROM {}",
        quote_str(&db_path(&src.files[0])),
        quote_ident(DB_ALIAS),
        table.qualified()
    )
}

/// Gives `true` when two schemas hold the same names and the same types, in the
/// same order.
fn same_columns(a: &Schema, b: &Schema) -> bool {
    a.len() == b.len()
        && a.columns
            .iter()
            .zip(&b.columns)
            .all(|(x, y)| x.name == y.name && x.sql_type == y.sql_type)
}

/// Writes a CSV delimiter as a SQL literal.
///
/// The option reader of DuckDB reads an escape sequence in this value. A tab
/// therefore stays a tab when it goes through SQL as `\t`, and a backslash
/// needs a second backslash.
fn delim_literal(d: char) -> String {
    match d {
        '\t' => "'\\t'".to_string(),
        '\\' => "'\\\\'".to_string(),
        _ => quote_str(&d.to_string()),
    }
}

/// Changes one character field of the CSV sniffer into the text that the
/// matching `read_csv` option needs.
///
/// The sniffer writes the words `(empty)` when the file uses no such character.
/// The option needs an empty text for that case.
fn sniffed_char(v: &str) -> &str {
    if v == "(empty)" { "" } else { v }
}

/// Asks the DuckDB sniffer for the dialect and the columns of one CSV file.
///
/// The sniffer gets the same options as the read call. The two therefore agree
/// about the file. The function takes the connection, because
/// [`Engine::set_agrees`] calls it on more than one connection at a time.
fn sniff_csv_on(
    conn: &Connection,
    file: &Path,
    delimiter: Option<char>,
    opts: &OpenOptions,
) -> Result<CsvSniff> {
    let mut args = vec![quote_str(&db_path(file))];
    if let Some(d) = delimiter {
        args.push(format!("delim = {}", delim_literal(d)));
    }
    if let Some(h) = opts.header {
        args.push(format!("header = {h}"));
    }
    if opts.all_varchar {
        args.push("all_varchar = true".into());
    }
    if opts.ignore_errors {
        args.push("ignore_errors = true".into());
    }
    if let Some(n) = opts.sample_size {
        args.push(format!("sample_size = {n}"));
    }
    let call = format!("sniff_csv({})", args.join(", "));

    // The field `Columns` holds one structure for each column. The call to
    // unnest makes one row for each of them, and the dialect repeats on
    // every row. One statement therefore runs the sniffer one time.
    let mut stmt = conn.prepare(&format!(
        "SELECT coalesce(Delimiter, ''), coalesce(Quote, ''), coalesce(Escape, ''), \
                coalesce(NewLineDelimiter, ''), coalesce(SkipRows, 0)::BIGINT, \
                coalesce(HasHeader, false), coalesce(DateFormat, ''), \
                coalesce(TimestampFormat, ''), coalesce(Prompt, ''), \
                coalesce(Comment, ''), col.name, col.type \
         FROM (SELECT Delimiter, Quote, Escape, NewLineDelimiter, SkipRows, HasHeader, \
                      DateFormat, TimestampFormat, Prompt, Comment, unnest(Columns) AS col \
               FROM {call})"
    ))?;
    let mut rows = stmt.query([])?;
    let mut out: Option<CsvSniff> = None;
    while let Some(r) = rows.next()? {
        let sniff = match &mut out {
            Some(s) => s,
            None => out.insert(CsvSniff {
                meta: CsvMeta {
                    delimiter: r.get(0)?,
                    quote: r.get(1)?,
                    escape: r.get(2)?,
                    new_line: r.get(3)?,
                    skip_rows: r.get(4)?,
                    has_header: r.get(5)?,
                    date_format: r.get(6)?,
                    timestamp_format: r.get(7)?,
                    prompt: r.get(8)?,
                },
                comment: r.get(9)?,
                columns: Vec::new(),
            }),
        };
        sniff.columns.push((r.get(10)?, r.get(11)?));
    }
    out.ok_or_else(|| anyhow::anyhow!("the CSV sniffer found no column"))
}

/// Writes the `read_csv` call that reads the file with the dialect and the
/// columns that the sniffer found.
///
/// The call sets `auto_detect = false`, so DuckDB accepts these values and does
/// not examine the file again. Refer to [`Engine::pin_csv`].
fn pinned_csv_expr(src: &Source, opts: &OpenOptions, s: &CsvSniff) -> Option<String> {
    if s.columns.is_empty() {
        return None;
    }
    let cols: Vec<String> = s
        .columns
        .iter()
        .map(|(name, ty)| format!("{}: {}", quote_str(name), quote_str(ty)))
        .collect();
    let mut args = vec![
        file_list(&src.files),
        "auto_detect = false".to_string(),
        format!("columns = {{{}}}", cols.join(", ")),
        format!("header = {}", s.meta.has_header),
        format!("skip = {}", s.meta.skip_rows.max(0)),
    ];
    // The sniffer gives these four values as the characters themselves. The
    // option reader of DuckDB reads an escape sequence in the value, so a
    // backslash must arrive as two backslashes.
    for (name, value) in [
        ("delim", s.meta.delimiter.as_str()),
        ("quote", s.meta.quote.as_str()),
        ("escape", s.meta.escape.as_str()),
        ("comment", s.comment.as_str()),
    ] {
        let v = sniffed_char(value).replace('\\', "\\\\");
        args.push(format!("{name} = {}", quote_str(&v)));
    }
    // The sniffer gives the line end as an escape sequence, such as `\n`. The
    // option takes `\r`, `\n` and `\r\n` only. A file that mixes them has no
    // value here, so the call leaves the option out and DuckDB finds the line
    // end for itself.
    let nl = sniffed_char(&s.meta.new_line);
    if matches!(nl, "\\r" | "\\n" | "\\r\\n") {
        args.push(format!("new_line = {}", quote_str(nl)));
    }
    // A file with a date in a form that is not the international one needs these
    // two. Without them, the reader would give an error on the first such value.
    for (name, value) in [
        ("dateformat", s.meta.date_format.as_str()),
        ("timestampformat", s.meta.timestamp_format.as_str()),
    ] {
        if !value.is_empty() {
            args.push(format!("{name} = {}", quote_str(value)));
        }
    }
    if opts.ignore_errors {
        args.push("ignore_errors = true".into());
    }
    Some(format!("read_csv({})", args.join(", ")))
}

/// Writes the `read_json` call that reads the file with a fixed column list.
///
/// Refer to [`Engine::pin_json`].
fn pinned_json_expr(src: &Source, schema: &Schema) -> Option<String> {
    if schema.is_empty() {
        return None;
    }
    let cols: Vec<String> = schema
        .columns
        .iter()
        .map(|c| format!("{}: {}", quote_str(&c.name), quote_str(&c.sql_type)))
        .collect();
    let format = json_format_option(src)
        .map(|f| format!(", {f}"))
        .unwrap_or_default();
    Some(format!(
        "read_json({}, maximum_depth = {MAX_JSON_DEPTH}{format}, columns = {{{}}})",
        file_list(&src.files),
        cols.join(", ")
    ))
}

/// Gives the option `format = 'array'` when each file of a JSON source holds a
/// list behind a byte order mark.
///
/// The JSON reader of DuckDB does not see the list behind the mark, and it
/// reads the whole file as one row. Refer to [`source::json_list_behind_bom`].
/// A file with no mark keeps the reader that finds the form of the file itself.
fn json_format_option(src: &Source) -> Option<&'static str> {
    let all = !src.files.is_empty()
        && src.files.iter().all(|f| source::json_list_behind_bom(f));
    all.then_some("format = 'array'")
}

/// Builds the `read_parquet` call or the `read_csv` call for this source.
fn build_read_expr(src: &Source, opts: &OpenOptions) -> String {
    let list = file_list(&src.files);
    match src.format {
        Format::Parquet => {
            let mut args = vec![list];
            if src.is_multi() {
                // The files of one set often hold their columns in a
                // different order.
                args.push("union_by_name = true".into());
            }
            format!("read_parquet({})", args.join(", "))
        }
        Format::Csv => {
            let mut args = vec![list, "auto_detect = true".into()];
            if let Some(d) = src.delimiter {
                args.push(format!("delim = {}", delim_literal(d)));
            }
            if let Some(h) = opts.header {
                args.push(format!("header = {h}"));
            }
            if opts.all_varchar {
                args.push("all_varchar = true".into());
            }
            if opts.ignore_errors {
                args.push("ignore_errors = true".into());
            }
            if let Some(n) = opts.sample_size {
                args.push(format!("sample_size = {n}"));
            }
            if src.is_multi() {
                args.push("union_by_name = true".into());
            }
            format!("read_csv({})", args.join(", "))
        }
        // The JSON reader finds the form of the file itself: one object for
        // each row, one list of objects, or one object with a list inside it.
        // A nested value stays nested, and the grid shows it as text.
        Format::Json => {
            // The reader of DuckDB walks a value with one call for each
            // level, in C++. A file that nests a thousand levels deep
            // therefore fills the stack of the thread and stops the whole
            // program, and no Rust code can catch that.
            //
            // With a limit, the reader stops at that level and gives the
            // value below it as text. A deep file then opens, and the record
            // view shows the remainder as one JSON value. That is a poor
            // view of a strange file, and it is much better than a program
            // that goes away.
            let mut args = vec![list, format!("maximum_depth = {MAX_JSON_DEPTH}")];
            if let Some(f) = json_format_option(src) {
                args.push(f.to_string());
            }
            if let Some(n) = opts.sample_size {
                // The reader looks at this number of rows before it decides
                // the types. The value -1 reads the whole file.
                args.push(format!("sample_size = {n}"));
            }
            if src.is_multi() {
                args.push("union_by_name = true".into());
            }
            format!("read_json_auto({})", args.join(", "))
        }
        // `Engine::open` refuses an Arrow file and a SQLite file in front of
        // this function, and it opens a database with an ATTACH and a
        // qualified name. None of the three values arrives here.
        Format::Arrow => unreachable!("Engine::open refuses an Arrow file"),
        Format::Sqlite => unreachable!("Engine::open refuses a SQLite file"),
        Format::DuckDb => unreachable!("a database opens with ATTACH"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("peruse-test-{tag}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Gives the size and the time of the last change of a file, so a test can
    /// assert that a sentinel did not change.
    fn stat_file(p: &Path) -> (u64, std::time::SystemTime) {
        let m = std::fs::metadata(p).unwrap();
        (m.len(), m.modified().unwrap())
    }

    fn write_csv(dir: &Path, name: &str, body: &str) -> PathBuf {
        let p = dir.join(name);
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(body.as_bytes()).unwrap();
        p
    }

    const SAMPLE: &str = "id,name,amount,when\n\
                          1,alice,10.5,2024-01-01\n\
                          2,bob,,2024-01-02\n\
                          3,carol,30.25,2024-01-03\n";

    #[test]
    fn the_profile_measures_each_column() {
        let d = tmpdir("profile");
        let p = write_csv(&d, "orders.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let prof = e.profile(&View::default(), "orders").unwrap();

        assert_eq!(prof.rows, 3);
        assert_eq!(prof.columns.len(), 4);
        let by = |n: &str| prof.columns.iter().find(|c| c.name == n).unwrap().clone();
        assert_eq!(by("id").nulls, 0);
        assert_eq!(by("id").distinct, 3);
        // The third row of the sample holds no amount.
        assert_eq!(by("amount").nulls, 1);
        // A length has a meaning for a column of text only.
        assert_eq!(by("name").max_len, Some(5));
        assert_eq!(by("id").max_len, None);
    }

    #[test]
    fn the_profile_finds_a_key_of_one_column() {
        let d = tmpdir("profile-key");
        let p = write_csv(&d, "t.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let prof = e.profile(&View::default(), "t").unwrap();
        assert_eq!(prof.key, vec![0], "the column `id` is the key");
        assert!(prof.key_is_exact);
    }

    #[test]
    fn the_profile_finds_a_key_of_two_columns() {
        // No column of this file is unique, and the pair (store, day) is.
        let d = tmpdir("profile-composite");
        let p = write_csv(
            &d,
            "sales.csv",
            "store,day,units\n\
             A,2024-01-01,5\n\
             A,2024-01-02,5\n\
             B,2024-01-01,3\n\
             B,2024-01-02,3\n",
        );
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let prof = e.profile(&View::default(), "sales").unwrap();
        assert_eq!(prof.key, vec![0, 1], "the pair (store, day) is the key");
    }

    #[test]
    fn a_column_that_holds_a_null_is_not_a_key() {
        // The column `amount` has three different values over three rows in
        // the eye of a count, because a NULL counts for nothing. A key must
        // still not hold a NULL.
        let d = tmpdir("profile-null-key");
        let p = write_csv(
            &d,
            "t.csv",
            "a,b\n1,x\n2,\n3,z\n",
        );
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let prof = e.profile(&View::default(), "t").unwrap();
        assert!(!prof.key.contains(&1), "a column with a NULL became a key");
    }

    #[test]
    fn the_profile_follows_the_filter_of_the_view() {
        let d = tmpdir("profile-filter");
        let p = write_csv(&d, "t.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let view = View {
            filter: Some("id > 1".into()),
            ..Default::default()
        };
        let prof = e.profile(&view, "t").unwrap();
        assert_eq!(prof.rows, 2, "the profile must measure the filtered rows");
    }

    #[test]
    fn a_file_with_no_row_gives_a_profile_with_no_key() {
        let d = tmpdir("profile-empty");
        let p = write_csv(&d, "t.csv", "a,b\n");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let prof = e.profile(&View::default(), "t").unwrap();
        assert_eq!(prof.rows, 0);
        assert!(prof.key.is_empty());
    }

    #[test]
    fn opens_json_lines_and_reads_schema_and_rows() {
        let d = tmpdir("ndjson");
        let p = write_csv(
            &d,
            "events.ndjson",
            "{\"id\": 1, \"user\": \"alice\", \"score\": 10.5}\n\
             {\"id\": 2, \"user\": \"bob\", \"score\": null}\n\
             {\"id\": 3, \"user\": \"carol\", \"score\": 30.25}\n",
        );
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert_eq!(e.source.format, Format::Json);

        let schema = e.describe(&View::default()).unwrap();
        let names: Vec<&str> = schema.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["id", "user", "score"]);
        assert_eq!(schema.columns[2].kind, CellKind::Number);

        let page = e.page(&View::default(), &schema, 10, 0).unwrap();
        assert_eq!(page.nrows, 3);
        assert_eq!(page.cell(0, 1), Some("alice"));
        // A JSON null is a SQL NULL, and not the text "null".
        assert_eq!(page.cell(1, 2), None);
    }

    #[test]
    fn opens_a_json_file_that_holds_one_list_of_objects() {
        let d = tmpdir("json-array");
        let p = write_csv(
            &d,
            "rows.json",
            "[{\"a\": 1, \"b\": \"x\"}, {\"a\": 2, \"b\": \"y\"}]",
        );
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let schema = e.describe(&View::default()).unwrap();
        let page = e.page(&View::default(), &schema, 10, 0).unwrap();
        assert_eq!(page.nrows, 2);
        assert_eq!(page.cell(1, 1), Some("y"));
    }

    #[test]
    fn a_json_file_is_not_seekable_until_it_is_indexed() {
        // A file of text has no block structure, so a jump to a far row must
        // read each row in front of it. The index removes that cost.
        let d = tmpdir("json-index");
        let p = write_csv(&d, "a.ndjson", "{\"a\": 1}\n{\"a\": 2}\n");
        let mut e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert!(!e.is_seekable());
        e.materialize().unwrap();
        assert!(e.is_seekable());
        let schema = e.describe(&View::default()).unwrap();
        assert_eq!(e.page(&View::default(), &schema, 10, 0).unwrap().nrows, 2);
    }

    #[test]
    fn an_arrow_file_gives_a_message_that_says_what_to_do() {
        // This build of DuckDB holds no reader for an Arrow IPC file. The
        // message must say so in words that the user can act on, and it must
        // not name a SQL function that the user never wrote.
        let d = tmpdir("arrow");
        let p = d.join("data.arrow");
        std::fs::write(&p, b"ARROW1\x00\x00rest of the file").unwrap();
        let msg = match Engine::open(p.to_str().unwrap(), &OpenOptions::default()) {
            Ok(_) => panic!("an Arrow file must not open"),
            Err(e) => format!("{e:#}"),
        };
        assert!(msg.contains("Arrow"), "{msg}");
        assert!(msg.contains("parquet"), "no way forward given: {msg}");
    }

    #[test]
    fn opens_csv_and_reads_schema_and_rows() {
        let d = tmpdir("open-csv");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert_eq!(e.source.format, Format::Csv);

        let view = View::default();
        let schema = e.describe(&view).unwrap();
        assert_eq!(
            schema.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["id", "name", "amount", "when"]
        );
        assert_eq!(schema.columns[0].kind, CellKind::Number);
        assert_eq!(schema.columns[1].kind, CellKind::Text);
        assert_eq!(schema.columns[3].kind, CellKind::Temporal, "date sniffed");

        assert_eq!(e.count(&view).unwrap(), 3);
        let page = e.page(&view, &schema, 10, 0).unwrap();
        assert_eq!(page.nrows, 3);
        assert_eq!(page.cell(0, 1), Some("alice"));
        assert_eq!(page.cell(1, 2), None, "empty CSV field is NULL");
    }

    #[test]
    fn paging_offsets_line_up() {
        let d = tmpdir("paging");
        let mut body = String::from("i\n");
        for i in 0..500 {
            body.push_str(&format!("{i}\n"));
        }
        let p = write_csv(&d, "n.csv", &body);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let view = View::default();
        let schema = e.describe(&view).unwrap();

        let page = e.page(&view, &schema, 10, 250).unwrap();
        assert_eq!(page.offset, 250);
        assert_eq!(page.cell(0, 0), Some("250"));
        assert_eq!(page.cell(9, 0), Some("259"));
        assert_eq!(page.abs_row(9), 259);

        // A page after the last row is empty. It is not an error.
        let tail = e.page(&view, &schema, 10, 9999).unwrap();
        assert_eq!(tail.nrows, 0);
    }

    #[test]
    fn filter_and_sort_change_what_pages_return() {
        let d = tmpdir("filter");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let schema = e.describe(&View::default()).unwrap();

        let filtered = View {
            filter: Some("amount IS NOT NULL".into()),
            sort: vec![crate::query::SortKey {
                column: "amount".into(),
                dir: crate::query::SortDir::Desc,
            }],
            ..Default::default()
        };
        assert_eq!(e.count(&filtered).unwrap(), 2);
        let page = e.page(&filtered, &schema, 10, 0).unwrap();
        assert_eq!(page.cell(0, 1), Some("carol"), "highest amount first");
        assert_eq!(page.cell(1, 1), Some("alice"));
    }

    #[test]
    fn column_stats_are_computed() {
        let d = tmpdir("stats");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let view = View::default();
        let schema = e.describe(&view).unwrap();

        let amount = &schema.columns[2];
        let s = e.column_stats(&view, amount, 5).unwrap();
        assert_eq!(s.n_total, 3);
        assert_eq!(s.n_present, 2);
        assert_eq!(s.null_count(), 1);
        assert_eq!(s.min.as_deref(), Some("10.5"));
        assert_eq!(s.max.as_deref(), Some("30.25"));
        assert!(s.histogram.is_some(), "numeric columns get a histogram");

        // The query must not use avg() on a column of text.
        let name = &schema.columns[1];
        let s = e.column_stats(&view, name, 5).unwrap();
        assert_eq!(s.n_distinct, 3);
        assert!(s.avg.is_none());
        assert_eq!(s.top.len(), 3);
    }

    #[test]
    fn distinct_estimate_never_exceeds_row_count() {
        let d = tmpdir("distinct");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let view = View::default();
        let schema = e.describe(&view).unwrap();
        for c in &schema.columns {
            let s = e.column_stats(&view, c, 0).unwrap();
            assert!(s.n_distinct <= s.n_present, "column {}", c.name);
        }
    }

    #[test]
    fn search_returns_offsets_that_match_paging() {
        let d = tmpdir("search");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let view = View::default();
        let schema = e.describe(&view).unwrap();

        let hits = e.search(&view, &schema, "carol", 0, 1000, 10, false).unwrap();
        assert_eq!(hits, vec![2]);
        // The offset must select the same row when the pager reads it.
        let page = e.page(&view, &schema, 1, hits[0]).unwrap();
        assert_eq!(page.cell(0, 1), Some("carol"));

        assert!(e.search(&view, &schema, "nobody", 0, 1000, 10, false).unwrap().is_empty());
        // The search ignores the case of the letters.
        assert_eq!(e.search(&view, &schema, "ALICE", 0, 1000, 10, false).unwrap(), vec![0]);
    }

    #[test]
    fn search_offsets_respect_the_active_sort() {
        let d = tmpdir("search-sorted");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let schema = e.describe(&View::default()).unwrap();
        let view = View {
            sort: vec![crate::query::SortKey {
                column: "id".into(),
                dir: crate::query::SortDir::Desc,
            }],
            ..Default::default()
        };
        let hits = e.search(&view, &schema, "alice", 0, 1000, 10, false).unwrap();
        assert_eq!(hits, vec![2], "alice is last when id descends");
        let page = e.page(&view, &schema, 1, hits[0]).unwrap();
        assert_eq!(page.cell(0, 1), Some("alice"));
    }

    #[test]
    fn tsv_delimiter_survives_sql_quoting() {
        let d = tmpdir("tsv");
        let p = write_csv(&d, "s.tsv", "a\tb\n1\thello world\n");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert_eq!(e.source.delimiter, Some('\t'));
        let schema = e.describe(&View::default()).unwrap();
        assert_eq!(schema.len(), 2, "tab split into two columns");
        let page = e.page(&View::default(), &schema, 5, 0).unwrap();
        assert_eq!(page.cell(0, 1), Some("hello world"));
    }

    /// Reads every cell of a view as text. The tests of the pinned read call
    /// compare the result with the values that the file holds.
    fn all_cells(e: &Engine) -> Vec<Vec<Option<String>>> {
        let view = View::default();
        let schema = e.describe(&view).unwrap();
        let page = e.page(&view, &schema, 1000, 0).unwrap();
        (0..page.nrows)
            .map(|r| {
                (0..page.ncols)
                    .map(|c| page.cell(r, c).map(|s| s.to_string()))
                    .collect()
            })
            .collect()
    }

    #[test]
    fn a_single_csv_file_gets_a_read_call_with_no_sniffer() {
        // Each statement against a file of text makes DuckDB examine the file
        // again, and that examination is the slow part of a page request. The
        // open operation therefore writes the dialect and the columns into the
        // read call one time.
        let d = tmpdir("pin-csv");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert!(
            e.scan_expr.contains("auto_detect = false"),
            "the read call still examines the file: {}",
            e.scan_expr
        );
        assert!(e.scan_expr.contains("columns = {"), "no column list: {}", e.scan_expr);
        // The panel shows the short call, and not the long one.
        assert!(
            !e.read_expr().contains("columns = {"),
            "the panel would show a column list: {}",
            e.read_expr()
        );
        // The dialect of the panel comes from the same examination.
        let meta = e.file_meta().unwrap();
        assert_eq!(meta.csv.unwrap().delimiter, ",");
    }

    #[test]
    fn a_set_of_csv_files_with_the_same_columns_gets_a_read_call_with_no_sniffer() {
        // Each file of the set has the same dialect and the same columns, so one
        // pinned call reads them all, and no statement examines the files again.
        let d = tmpdir("pin-csv-multi");
        write_csv(&d, "a.csv", "id,name\n1,x\n2,y\n");
        write_csv(&d, "b.csv", "id,name\n3,z\n");
        let pattern = format!("{}/*.csv", d.to_string_lossy());
        let e = Engine::open(&pattern, &OpenOptions::default()).unwrap();
        assert!(e.scan_expr.contains("auto_detect = false"), "{}", e.scan_expr);
        assert!(!e.scan_expr.contains("union_by_name"), "{}", e.scan_expr);
        assert_eq!(e.count(&View::default()).unwrap(), 3);
        let schema = e.base_schema().clone();
        let page = e.page(&View::default(), &schema, 10, 0).unwrap();
        let ids: Vec<&str> = (0..page.nrows).map(|r| page.cell(r, 0).unwrap()).collect();
        assert_eq!(ids, ["1", "2", "3"]);
        assert_eq!(page.cell(2, 1), Some("z"));
        assert_eq!(e.file_meta().unwrap().csv.unwrap().delimiter, ",");
    }

    #[test]
    fn a_set_of_csv_files_that_differ_keeps_the_read_call_that_finds_the_columns() {
        // Two files of one set can hold different columns, a different order of
        // the columns or a different type, and `union_by_name` reads each file
        // with its own columns. One column list cannot serve them all.
        for (tag, b) in [
            ("names", "id,other\n3,z\n"),
            ("order", "name,id\nz,3\n"),
            ("types", "id,name\n3.5,z\n"),
        ] {
            let d = tmpdir(&format!("pin-csv-differ-{tag}"));
            write_csv(&d, "a.csv", "id,name\n1,x\n2,y\n");
            write_csv(&d, "b.csv", b);
            let pattern = format!("{}/*.csv", d.to_string_lossy());
            let e = Engine::open(&pattern, &OpenOptions::default()).unwrap();
            assert!(!e.scan_expr.contains("auto_detect = false"), "{tag}: {}", e.scan_expr);
            assert!(e.scan_expr.contains("union_by_name"), "{tag}: {}", e.scan_expr);
            assert_eq!(e.count(&View::default()).unwrap(), 3, "{tag}");
        }
    }

    #[test]
    fn a_set_of_parquet_files_with_the_same_columns_gets_a_read_call_with_no_union() {
        let d = tmpdir("pq-set-same");
        let conn = Connection::open_in_memory().unwrap();
        let files = PIN_PARQUET_FILES as u64;
        let copies: String = (0..files)
            .map(|i| {
                format!(
                    "COPY (SELECT {i} * 10 + n AS id, {{'a': n, 'b': 'x'}} AS s FROM range(10) t(n)) \
                     TO '{}/p{i:03}.parquet' (FORMAT parquet);\n",
                    db_path(&d)
                )
            })
            .collect();
        conn.execute_batch(&copies).unwrap();
        let pattern = format!("{}/*.parquet", d.to_string_lossy());
        let e = Engine::open(&pattern, &OpenOptions::default()).unwrap();
        assert!(!e.scan_expr.contains("union_by_name"), "{}", e.scan_expr);
        let view = View::default();
        assert_eq!(e.count(&view).unwrap(), files * 10);
        let schema = e.describe(&view).unwrap();
        assert_eq!(schema.len(), 2);
        let page = e.page(&view, &schema, 3, 19).unwrap();
        assert_eq!(text_at(&page, 0, 0).as_deref(), Some("19"));
        assert_eq!(text_at(&page, 1, 0).as_deref(), Some("20"));
        assert_eq!(text_at(&page, 2, 1).as_deref(), Some("{'a': 1, 'b': x}"));

        // A small set keeps the call with `union_by_name`. The comparison
        // would cost more than it saves.
        let small = format!("{}/p00*.parquet", d.to_string_lossy());
        let e = Engine::open(&small, &OpenOptions::default()).unwrap();
        assert!(e.scan_expr.contains("union_by_name"), "{}", e.scan_expr);
        assert!(e.parquet_set_agrees());
    }

    #[test]
    fn a_set_of_parquet_files_that_differ_keeps_the_read_call_with_the_union() {
        // Each second file differs from the first file in one way. The plain
        // call would read the columns of the first file only.
        for (tag, second) in [
            ("order", "SELECT 'y' AS name, 3 AS id"),
            ("type", "SELECT 3.5 AS id, 'y' AS name"),
            ("missing", "SELECT 3 AS id"),
            ("more", "SELECT 3 AS id, 'y' AS name, true AS flag"),
            ("nested", "SELECT 3 AS id, {'a': 1} AS name"),
            ("name", "SELECT 3 AS ID, 'y' AS label"),
        ] {
            let d = tmpdir(&format!("pq-set-differ-{tag}"));
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(&format!(
                "COPY (SELECT 1 AS id, 'x' AS name UNION ALL SELECT 2, 'z') \
                 TO '{0}/a.parquet' (FORMAT parquet);
                 COPY ({second}) TO '{0}/b.parquet' (FORMAT parquet);",
                db_path(&d)
            ))
            .unwrap();
            let pattern = format!("{}/*.parquet", d.to_string_lossy());
            let e = Engine::open(&pattern, &OpenOptions::default()).unwrap();
            assert!(!e.parquet_set_agrees(), "{tag}");
            assert!(e.scan_expr.contains("union_by_name"), "{tag}: {}", e.scan_expr);
            assert_eq!(e.count(&View::default()).unwrap(), 3, "{tag}");
        }
    }

    #[test]
    fn the_pinned_read_call_keeps_quotation_marks_and_line_ends() {
        // A quoted value can hold the delimiter, a line end and a quotation
        // mark. The pinned call must carry the quote character and the escape
        // character, or each of these three values would arrive broken.
        let d = tmpdir("pin-quotes");
        let p = write_csv(
            &d,
            "q.csv",
            "a,b\n1,\"hello, world\"\n2,\"line\nbreak\"\n3,\"say \"\"hi\"\"\"\n",
        );
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let rows = all_cells(&e);
        assert_eq!(rows.len(), 3, "a line end inside a value split a row: {rows:?}");
        assert_eq!(rows[0][1].as_deref(), Some("hello, world"));
        assert_eq!(rows[1][1].as_deref(), Some("line\nbreak"));
        assert_eq!(rows[2][1].as_deref(), Some("say \"hi\""));
    }

    #[test]
    fn the_pinned_read_call_keeps_a_delimiter_that_the_sniffer_found() {
        // The extension `.dat` names no delimiter, so the sniffer finds the
        // semicolon. The pinned call must carry what the sniffer found.
        let d = tmpdir("pin-semicolon");
        let p = write_csv(&d, "s.dat", "a;b;c\n1;two;3.5\n4;five;6.5\n");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let schema = e.describe(&View::default()).unwrap();
        assert_eq!(schema.len(), 3, "the semicolon did not split the row");
        assert!(e.scan_expr.contains("delim = ';'"), "{}", e.scan_expr);
        let rows = all_cells(&e);
        assert_eq!(rows[1][1].as_deref(), Some("five"));
    }

    #[test]
    fn the_pinned_read_call_keeps_a_carriage_return_line_end() {
        let d = tmpdir("pin-crlf");
        let p = write_csv(&d, "s.csv", "a,b\r\n1,x\r\n2,y\r\n");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let rows = all_cells(&e);
        assert_eq!(rows.len(), 2);
        // A carriage return that stays in the value would break this test.
        assert_eq!(rows[0][1].as_deref(), Some("x"));
        assert_eq!(rows[1][1].as_deref(), Some("y"));
    }

    #[test]
    fn the_pinned_read_call_keeps_a_date_format_that_is_not_the_international_one() {
        // The sniffer finds the form of the date. The pinned call must carry
        // that form, or the reader would give an error on the first value.
        let d = tmpdir("pin-dateformat");
        let p = write_csv(&d, "s.csv", "d\n31/12/2024\n01/01/2025\n30/06/2025\n");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let rows = all_cells(&e);
        assert_eq!(rows.len(), 3, "the reader lost a row: {rows:?}");
        assert_eq!(rows[0][0].as_deref(), Some("2024-12-31"));
        assert_eq!(rows[2][0].as_deref(), Some("2025-06-30"));
    }

    #[test]
    fn the_pinned_read_call_keeps_a_comment_row_out_of_the_data() {
        let d = tmpdir("pin-comment");
        let p = write_csv(&d, "s.csv", "# a note\na,b\n1,x\n# another note\n2,y\n");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let rows = all_cells(&e);
        assert_eq!(rows.len(), 2, "a comment row became data: {rows:?}");
        assert_eq!(rows[1][1].as_deref(), Some("y"));
    }

    #[test]
    fn the_pinned_read_call_keeps_a_file_that_has_no_header_row() {
        let d = tmpdir("pin-no-header");
        let p = write_csv(&d, "s.csv", "1,alice\n2,bob\n3,carol\n");
        let opts = OpenOptions {
            header: Some(false),
            ..Default::default()
        };
        let e = Engine::open(p.to_str().unwrap(), &opts).unwrap();
        let rows = all_cells(&e);
        assert_eq!(rows.len(), 3, "the first row became a header: {rows:?}");
        assert_eq!(rows[0][1].as_deref(), Some("alice"));
    }

    #[test]
    fn a_json_file_gets_a_read_call_with_a_fixed_column_list() {
        // The JSON reader finds the fields for each statement, in the same way
        // as the CSV sniffer.
        let d = tmpdir("pin-json");
        let p = write_csv(
            &d,
            "e.ndjson",
            "{\"id\": 1, \"user\": \"alice\"}\n{\"id\": 2, \"user\": \"bob\"}\n",
        );
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert!(e.scan_expr.contains("columns = {"), "no column list: {}", e.scan_expr);
        let rows = all_cells(&e);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1][1].as_deref(), Some("bob"));
    }

    /// Writes a Parquet file with `rows` rows and small row groups.
    ///
    /// The test writes the file with a connection of its own. The engine never
    /// writes a file.
    fn write_parquet(dir: &Path, name: &str, rows: u64) -> PathBuf {
        let p = dir.join(name);
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT i AS id, ('name ' || i) AS label FROM range({rows}) t(i)) \
             TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 2048);",
            db_path(&p)
        ))
        .unwrap();
        p
    }

    #[test]
    fn a_sorted_window_and_a_deep_filtered_window_read_the_correct_rows() {
        // The engine lets DuckDB read a page of the grid in two steps: the sort
        // column or the filter column first, and the other columns of the page
        // rows after that. The rows and their order must not change.
        let d = tmpdir("late-materialization");
        let p = write_parquet(&d, "t.parquet", 20_000);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert_eq!(
            e.current_setting("late_materialization_max_rows").as_deref(),
            Some(LATE_MATERIALIZATION_ROWS.to_string().as_str())
        );
        let schema = e.base_schema().clone();
        let ids = |page: &RowPage| -> Vec<(u64, String)> {
            (0..page.nrows)
                .map(|r| {
                    (
                        page.cell(r, 0).unwrap().parse().unwrap(),
                        page.cell(r, 1).unwrap().to_string(),
                    )
                })
                .collect()
        };

        let sorted = View {
            sort: vec![crate::query::SortKey {
                column: "id".into(),
                dir: crate::query::SortDir::Desc,
            }],
            ..Default::default()
        };
        let got = ids(&e.page(&sorted, &schema, 600, 100).unwrap());
        let want: Vec<(u64, String)> =
            (0..600).map(|k| 19_899 - k).map(|i| (i, format!("name {i}"))).collect();
        assert_eq!(got, want, "a sorted window of 600 rows");

        let filtered = View {
            filter: Some("id % 7 = 3".into()),
            ..Default::default()
        };
        let got = ids(&e.page(&filtered, &schema, 600, 1500).unwrap());
        let want: Vec<(u64, String)> = (1500..2100)
            .map(|k| k * 7 + 3)
            .map(|i| (i, format!("name {i}")))
            .collect();
        assert_eq!(got, want, "a window deep in a filtered view");
    }

    #[test]
    fn the_parquet_sizes_and_encodings_come_from_the_columns() {
        // The panel reads the facts of each column, and the sizes of the file
        // and the list of the encodings come from those facts. The numbers must
        // agree with the numbers of the footer.
        let d = tmpdir("parquet-meta");
        let p = write_parquet(&d, "t.parquet", 10_000);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let meta = e.file_meta().unwrap();
        let pq = meta.parquet.expect("a Parquet file has a footer");

        assert_eq!(pq.num_rows, 10_000);
        assert_eq!(pq.num_row_groups, 5, "2048 rows in each group");
        assert_eq!(
            pq.row_group_bytes.len() as u64,
            pq.num_row_groups,
            "one size for each row group"
        );
        assert_eq!(meta.columns.len(), 2);

        // The sizes of the file are the sums of the sizes of the columns.
        assert!(pq.total_compressed > 0 && pq.total_uncompressed > 0);
        assert_eq!(
            pq.total_compressed,
            meta.columns.iter().map(|c| c.compressed).sum::<u64>()
        );
        assert_eq!(
            pq.total_uncompressed,
            meta.columns.iter().map(|c| c.uncompressed).sum::<u64>()
        );
        // The sizes of the row groups also add up to the size of the file.
        assert_eq!(
            pq.row_group_bytes.iter().sum::<u64>(),
            pq.total_uncompressed
        );

        // Each name of an encoding arrives one time, and no name holds a
        // separator.
        assert!(!pq.encodings.is_empty(), "no encoding named");
        let mut sorted = pq.encodings.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted, pq.encodings, "an encoding was named two times");
        assert!(pq.encodings.iter().all(|s| !s.contains('/')));
        assert!(!pq.compression.is_empty(), "no codec named");
    }

    #[test]
    fn the_band_measures_each_column_of_the_view_in_one_query() {
        let d = tmpdir("band");
        let p = write_csv(&d, "t.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let schema = e.describe(&View::default()).unwrap();
        let band = e.column_band(&View::default(), &schema.columns, true).unwrap();

        assert_eq!(band.len(), 4, "one brief for each column");
        let by = |n: &str| band.iter().find(|b| b.column == n).unwrap().clone();
        assert_eq!(by("id").n_total, 3);
        assert_eq!(by("id").n_present, 3);
        assert_eq!(by("id").null_count(), 0);
        assert_eq!(by("id").n_distinct, Some(3));
        assert_eq!(by("id").min.as_deref(), Some("1"));
        assert_eq!(by("id").max.as_deref(), Some("3"));
        // The third row of the sample holds no amount.
        assert_eq!(by("amount").null_count(), 1);
        assert!((by("amount").null_pct() - 100.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn the_band_follows_the_filter_of_the_view() {
        // The band describes what the grid shows. A NULL share over the whole
        // file would be a lie under a filter.
        let d = tmpdir("band-filter");
        let p = write_csv(&d, "t.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let schema = e.describe(&View::default()).unwrap();
        let view = View {
            filter: Some("name = 'bob'".into()),
            ..Default::default()
        };
        let band = e.column_band(&view, &schema.columns, true).unwrap();
        let amount = band.iter().find(|b| b.column == "amount").unwrap();
        assert_eq!(amount.n_total, 1);
        assert_eq!(amount.n_present, 0, "the one row of bob holds no amount");
        assert_eq!(amount.null_pct(), 100.0);
        assert_eq!(amount.min, None, "each value of the column is NULL");
    }

    #[test]
    fn the_band_of_a_parquet_file_comes_from_the_footer() {
        // The footer holds the number of rows and the number of NULL values of
        // each column. The compact band needs nothing more, so it costs no scan
        // of the data, also on a file of some gigabytes.
        let d = tmpdir("band-footer");
        let p = d.join("t.parquet");
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT i AS id, CASE WHEN i % 4 = 0 THEN NULL ELSE ('n' || i) END AS label \
             FROM range(1000) t(i)) TO '{}' (FORMAT parquet);",
            db_path(&p)
        ))
        .unwrap();

        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let schema = e.describe(&View::default()).unwrap();
        let meta = e.file_meta().unwrap();
        let footer = footer_briefs(&meta, &schema.columns).expect("the footer answers");

        assert_eq!(footer.len(), 2);
        assert_eq!(footer[0].n_total, 1000);
        assert_eq!(footer[0].null_count(), 0);
        assert_eq!(footer[1].null_count(), 250, "one row in four holds no label");
        // The footer holds no count of the different values, so the band knows
        // that it did not measure one.
        assert!(footer.iter().all(|b| b.n_distinct.is_none()));

        // The numbers of the footer must be the numbers of a full scan.
        let scanned = e.column_band(&View::default(), &schema.columns, true).unwrap();
        for (f, s) in footer.iter().zip(&scanned) {
            assert_eq!(f.n_total, s.n_total, "{}", f.column);
            assert_eq!(f.n_present, s.n_present, "{}", f.column);
        }
    }

    #[test]
    fn the_compact_band_measures_the_counts_and_leaves_the_rest_unknown() {
        // The compact band draws the share of NULL values alone, so the engine
        // must not measure the three facts that only the detailed band draws.
        // The counts must still be the counts of a full measurement.
        let d = tmpdir("band-compact");
        let p = d.join("t.csv");
        std::fs::write(
            &p,
            "id,name\n1,alice\n2,\n3,carol\n4,\n5,erin\n",
        )
        .unwrap();

        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let schema = e.describe(&View::default()).unwrap();

        let compact = e.column_band(&View::default(), &schema.columns, false).unwrap();
        let full = e.column_band(&View::default(), &schema.columns, true).unwrap();
        assert_eq!(compact.len(), 2);

        for (c, f) in compact.iter().zip(&full) {
            assert_eq!(c.n_total, f.n_total, "{}", c.column);
            assert_eq!(c.n_present, f.n_present, "{}", c.column);
            // `None` says that Peruse did not measure these, so the detailed
            // band asks again instead of drawing a blank.
            assert_eq!(c.n_distinct, None, "{}", c.column);
            assert_eq!(c.min, None, "{}", c.column);
            assert_eq!(c.max, None, "{}", c.column);
        }
        assert_eq!(compact[1].n_total, 5);
        assert_eq!(compact[1].n_present, 3, "two rows hold no name");
        // The full measurement does give the three facts.
        assert_eq!(full[1].n_distinct, Some(3));
        assert_eq!(full[1].min.as_deref(), Some("alice"));
    }

    #[test]
    fn a_file_of_text_that_the_reader_cannot_read_names_the_options_of_peruse() {
        // DuckDB lists its fixes in its own words: `ignore_errors=true`,
        // `delimiter=','`. A user of Peruse types `--ignore-errors`, and the
        // message of DuckDB never says so.
        //
        // A file with two kinds of line ending is the way to reach this state
        // that a user meets by accident: a file that a program on Windows wrote
        // one row at a time can hold both kinds.
        let d = tmpdir("bad-csv");
        let p = d.join("mixed.csv");
        std::fs::write(&p, "id,name\n1,alice\n2,bob\r\n").unwrap();

        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default())
            .map(|_| ())
            .unwrap_err();
        let msg = format!("{e:#}");

        for option in [
            "--delimiter",
            "--no-header",
            "--all-varchar",
            "--ignore-errors",
            "--sample-size",
        ] {
            assert!(msg.contains(option), "the message does not name {option}:\n{msg}");
        }
        assert!(
            msg.contains("line ending"),
            "the message must name the cause that a user meets:\n{msg}"
        );
        // The list of fixes of DuckDB is gone, and its reason stays.
        assert!(!msg.contains("ignore_errors=true"), "the words of DuckDB stayed:\n{msg}");
        assert!(msg.contains("The reader said:"), "the reason of DuckDB went away:\n{msg}");
        // The message must stay short enough to read on a terminal. The message of
        // DuckDB by itself runs to more than twenty lines.
        assert!(msg.lines().count() <= 16, "the message is too long:\n{msg}");
        // A line that ends with a colon promises a list. The last line of the
        // part from DuckDB must therefore not end with one.
        let last = msg.lines().last().unwrap_or("").trim().to_string();
        assert!(
            !last.ends_with(':'),
            "the message ends with a heading and no list under it: {last:?}"
        );
    }

    #[test]
    fn a_failure_that_is_not_the_sniffer_keeps_its_own_message() {
        // Only the sniffer has that list of fixes. A file that is not there must
        // not get advice about a delimiter.
        let d = tmpdir("no-such-file");
        let p = d.join("not-there.parquet");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default())
            .map(|_| ())
            .unwrap_err();
        let msg = format!("{e:#}");
        assert!(!msg.contains("--delimiter"), "advice that does not fit:\n{msg}");
    }

    #[test]
    fn a_partial_set_of_null_counts_in_the_footer_gives_no_count() {
        // A Parquet writer may leave the statistics out, and it may leave them
        // out of some row groups and not others. The function `sum` skips a NULL
        // input, so a partial set of counts adds up to a number that looks
        // correct and is too small. The band and the metadata panel would then
        // show a share of NULL values that is wrong.
        //
        // DuckDB always writes the statistics, so a file with a partial set is
        // not one that this test can write. The test therefore drives the same
        // expression that `parquet_column_stats` uses over a list of values, one
        // list with a hole in it and one list without.
        let conn = Connection::open_in_memory().unwrap();
        let guard = "SELECT CASE WHEN count(*) = count(n) THEN sum(n)::BIGINT END FROM ";

        let partial: Option<i64> = conn
            .query_row(
                &format!("{guard} (VALUES (1), (CAST(NULL AS BIGINT)), (3)) AS t(n)"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(partial, None, "a row group with no statistic must give none");

        let whole: Option<i64> = conn
            .query_row(&format!("{guard} (VALUES (1), (2), (3)) AS t(n)"), [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(whole, Some(6), "a full set must still add up");

        // Without the guard the partial set gives 4, which is the fault.
        let unguarded: Option<i64> = conn
            .query_row(
                "SELECT sum(n)::BIGINT FROM (VALUES (1), (CAST(NULL AS BIGINT)), (3)) AS t(n)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(unguarded, Some(4), "this is the number that looks correct");
    }

    #[test]
    fn the_footer_cannot_answer_for_a_column_that_holds_a_structure() {
        // The footer names each leaf by its path, such as `s.a`. It therefore
        // holds no row for the column `s`, and the band must measure the columns
        // with a query instead of showing a wrong number.
        let d = tmpdir("band-footer-struct");
        let p = d.join("t.parquet");
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT i AS id, {{'a': i, 'b': 'x'}} AS s FROM range(10) t(i)) \
             TO '{}' (FORMAT parquet);",
            db_path(&p)
        ))
        .unwrap();

        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let schema = e.describe(&View::default()).unwrap();
        let meta = e.file_meta().unwrap();
        assert!(footer_briefs(&meta, &schema.columns).is_none());

        // The query answers for the same columns. A structure has no order, so
        // it has no smallest value and no largest value.
        let band = e.column_band(&View::default(), &schema.columns, true).unwrap();
        let s = band.iter().find(|b| b.column == "s").unwrap();
        assert_eq!(s.n_total, 10);
        assert_eq!(s.n_present, 10);
        assert_eq!(s.min, None);
        assert!(s.n_distinct.is_some(), "a structure still has a count");
    }

    /// Prints what the detail band costs on a file that the caller names.
    ///
    /// The test does not assert. It measures the two ways that the band gets its
    /// facts, so a person can see the difference between them:
    ///
    /// ```text
    /// PERUSE_BAND_FILE=sample/sample.parquet cargo test --release -p peruse-core \
    ///     the_cost_of_the_band -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "prints times instead of asserting"]
    fn the_cost_of_the_band() {
        let Ok(path) = std::env::var("PERUSE_BAND_FILE") else {
            println!("set PERUSE_BAND_FILE to the path of a file");
            return;
        };
        let e = Engine::open(&path, &OpenOptions::default()).unwrap();
        let schema = e.describe(&View::default()).unwrap();
        let cols = &schema.columns;
        println!("{path}\n{} columns", cols.len());

        let t = std::time::Instant::now();
        let meta = e.file_meta().unwrap();
        let read_footer = t.elapsed();
        let t = std::time::Instant::now();
        let footer = footer_briefs(&meta, cols);
        println!(
            "footer            {:>9.1} ms (+{:.1} ms) {}",
            read_footer.as_secs_f64() * 1000.0,
            t.elapsed().as_secs_f64() * 1000.0,
            if footer.is_some() { "answers" } else { "cannot answer" }
        );

        for (label, view) in [
            ("band, whole file", View::default()),
            (
                "band, filtered",
                View {
                    filter: Some(format!("{} IS NOT NULL", quote_ident(&cols[0].name))),
                    ..Default::default()
                },
            ),
        ] {
            let t = std::time::Instant::now();
            let n = e.column_band(&view, cols, true).unwrap().len();
            println!(
                "{label:<18}{:>9.1} ms ({n} columns)",
                t.elapsed().as_secs_f64() * 1000.0
            );
        }

        // The statistics panel measures one column. The band measures all of
        // them, so the two numbers say what the band costs beside the panel.
        let t = std::time::Instant::now();
        e.column_stats(&View::default(), &cols[0], 8).unwrap();
        println!(
            "stats, one column {:>9.1} ms",
            t.elapsed().as_secs_f64() * 1000.0
        );
    }

    #[test]
    fn a_band_of_no_columns_asks_the_engine_nothing() {
        let d = tmpdir("band-empty");
        let p = write_csv(&d, "t.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert!(e.column_band(&View::default(), &[], true).unwrap().is_empty());
    }

    #[test]
    fn a_page_keeps_the_order_of_its_rows_through_the_projection() {
        // The page statement takes the rows inside and changes their values
        // outside. The rows must arrive in the order of the view. A file with
        // many rows makes DuckDB use each of its threads, so a projection that
        // mixed the rows would show here.
        let d = tmpdir("page-order");
        let p = write_parquet(&d, "t.parquet", 200_000);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let schema = e.describe(&View::default()).unwrap();

        // The order of the file.
        let page = e.page(&View::default(), &schema, 50, 1000).unwrap();
        assert_eq!(page.nrows, 50);
        for r in 0..50 {
            assert_eq!(page.cell(r, 0), Some((1000 + r).to_string().as_str()));
        }

        // The order of a sort.
        let sorted = View {
            sort: vec![crate::query::SortKey {
                column: "id".into(),
                dir: crate::query::SortDir::Desc,
            }],
            ..Default::default()
        };
        let page = e.page(&sorted, &schema, 50, 0).unwrap();
        for r in 0..50 {
            assert_eq!(page.cell(r, 0), Some((199_999 - r).to_string().as_str()));
        }

        // The order of a sort, with a filter.
        let filtered = View {
            filter: Some("id % 3 = 0".into()),
            ..sorted.clone()
        };
        let page = e.page(&filtered, &schema, 20, 0).unwrap();
        // 199,998 is the largest number below 200,000 that 3 divides.
        for r in 0..20 {
            assert_eq!(page.cell(r, 0), Some((199_998 - 3 * r).to_string().as_str()));
        }
    }

    #[test]
    fn a_search_gives_the_first_matches_across_the_window_it_reads_first() {
        // The search reads a window of 8192 rows in front of the cursor, and
        // then the remainder. The matches of the two parts must join into one
        // list that holds the first matches of the view, in order.
        let d = tmpdir("search-window");
        let mut body = String::from("id,note\n");
        for i in 0..20_000u32 {
            let note = if i % 5_000 == 4_999 { "needle" } else { "plain" };
            body.push_str(&format!("{i},{note}\n"));
        }
        let p = write_csv(&d, "s.csv", &body);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let view = View::default();
        let schema = e.describe(&view).unwrap();

        // The first match is inside the window, and the other three are not.
        let hits = e.search(&view, &schema, "needle", 0, 20_000, 10, false).unwrap();
        assert_eq!(hits, vec![4_999, 9_999, 14_999, 19_999]);

        // A limit that the window fills must not read the remainder, and it must
        // still give the first match.
        let hits = e.search(&view, &schema, "needle", 0, 20_000, 1, false).unwrap();
        assert_eq!(hits, vec![4_999]);

        // A limit that the window does not fill takes matches from both parts,
        // in order, and it stops at the limit.
        let hits = e.search(&view, &schema, "needle", 0, 20_000, 3, false).unwrap();
        assert_eq!(hits, vec![4_999, 9_999, 14_999]);

        // Backward search takes the matches nearest the end of the range and
        // returns them in ascending order.
        let hits = e.search(&view, &schema, "needle", 0, 20_000, 2, true).unwrap();
        assert_eq!(hits, vec![14_999, 19_999]);

        // A part that starts after the first match rebases the offsets.
        let hits = e.search(&view, &schema, "needle", 10_000, 10_000, 10, false).unwrap();
        assert_eq!(hits, vec![14_999, 19_999]);

        // A needle that no row holds reads every row of the part and finds none.
        assert!(e.search(&view, &schema, "nothing", 0, 20_000, 10, false).unwrap().is_empty());

        // A limit of zero rows asks for nothing.
        assert!(e.search(&view, &schema, "needle", 0, 20_000, 0, false).unwrap().is_empty());
    }

    #[test]
    fn a_search_over_a_sorted_view_gives_the_first_matches_in_the_sorted_order() {
        // A sorted view reads its part in one statement, because each window
        // would need its own sort. The offsets must still follow the sort.
        let d = tmpdir("search-window-sorted");
        let mut body = String::from("id,note\n");
        for i in 0..20_000u32 {
            let note = if i % 5_000 == 4_999 { "needle" } else { "plain" };
            body.push_str(&format!("{i},{note}\n"));
        }
        let p = write_csv(&d, "s.csv", &body);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let view = View {
            sort: vec![crate::query::SortKey {
                column: "id".into(),
                dir: crate::query::SortDir::Desc,
            }],
            ..Default::default()
        };
        let schema = e.describe(&View::default()).unwrap();
        let hits = e.search(&view, &schema, "needle", 0, 20_000, 10, false).unwrap();
        // With the identifiers in falling order, row 19,999 comes first.
        assert_eq!(hits, vec![0, 5_000, 10_000, 15_000]);
        // The offset must select a row that matches.
        let page = e.page(&view, &schema, 1, hits[1]).unwrap();
        assert_eq!(page.cell(0, 1), Some("needle"));
    }

    #[test]
    fn a_search_finds_a_needle_that_holds_a_wildcard_character() {
        // The search uses contains() and not LIKE, so `%` and `_` are plain
        // characters. A user who looks for "50%" must not match "509".
        let d = tmpdir("search-wildcard");
        let p = write_csv(&d, "s.csv", "note\n50% off\n509 items\nsale_price\nsaleXprice\n");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let view = View::default();
        let schema = e.describe(&view).unwrap();
        assert_eq!(e.search(&view, &schema, "50%", 0, 100, 10, false).unwrap(), vec![0]);
        assert_eq!(e.search(&view, &schema, "sale_", 0, 100, 10, false).unwrap(), vec![2]);
    }

    #[test]
    fn csv_indexing_preserves_contents_and_enables_seeking() {
        let d = tmpdir("materialize");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let mut e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert!(!e.is_seekable(), "raw CSV is a stream");

        let view = View::default();
        let before = e.describe(&view).unwrap();
        e.materialize().unwrap();
        assert!(e.is_seekable());

        let after = e.describe(&view).unwrap();
        assert_eq!(before.len(), after.len());
        assert_eq!(e.count(&view).unwrap(), 3);
        let page = e.page(&view, &after, 10, 1).unwrap();
        assert_eq!(page.cell(0, 1), Some("bob"));

        // A second call makes no change.
        e.materialize().unwrap();
        assert_eq!(e.count(&view).unwrap(), 3);
    }

    #[test]
    fn a_deep_file_in_a_set_of_json_files_is_refused_and_does_not_crash() {
        // The reader of DuckDB examines each file of a set. Before this test,
        // the open checked the first file only, and a deep second file filled
        // the stack and stopped the whole program with no message.
        let d = tmpdir("deep-set");
        write_csv(&d, "a.json", "[{\"a\": 1}]");
        let deep = format!("[{}1{}]", "{\"a\":".repeat(100_000), "}".repeat(100_000));
        write_csv(&d, "b.json", &deep);
        let glob = format!("{}/*.json", d.to_string_lossy());
        let err = Engine::open(&glob, &OpenOptions::default()).err().expect("the deep set opened");
        let msg = err.to_string();
        assert!(msg.contains("b.json") && msg.contains("nests deeper"), "{msg}");
    }

    #[test]
    fn a_deep_compressed_json_file_is_refused_and_does_not_crash() {
        // The depth test read the bytes of the file, and the bytes of a
        // compressed file are not JSON. Before this test, a file of 77 bytes
        // with 3000 levels filled the stack and stopped the whole program.
        let d = tmpdir("deep-gz");
        let conn = Connection::open_in_memory().unwrap();
        let write = |name: &str, levels: usize| {
            let p = db_path(&d.join(name));
            conn.execute_batch(&format!(
                "COPY (SELECT (repeat('{{\"a\":', {levels}) || '1' || repeat('}}', {levels}))::JSON AS j \
                 FROM range(3)) TO {} (FORMAT json, COMPRESSION gzip)",
                quote_str(&p)
            ))
            .unwrap();
            p
        };
        let deep = write("deep.ndjson.gz", 3000);
        let err = Engine::open(&deep, &OpenOptions::default()).err().expect("the deep file opened");
        assert!(err.to_string().contains("nests deeper"), "{err}");

        // A compressed file of usual depth still opens, and a deep file in a
        // set of them is still found.
        let flat = write("flat.ndjson.gz", 20);
        let e = Engine::open(&flat, &OpenOptions::default()).unwrap();
        assert_eq!(e.count(&View::default()).unwrap(), 3);
        let glob = format!("{}/*.ndjson.gz", db_path(&d));
        let err = Engine::open(&glob, &OpenOptions::default()).err().expect("the deep set opened");
        assert!(err.to_string().contains("deep.ndjson.gz"), "{err}");
    }

    #[test]
    fn the_blocks_of_a_process_that_stopped_are_removed() {
        // A kill during a large sort left 1.5 GB below the temporary
        // directory, and nothing removed it.
        let d = tmpdir("temp-left");
        for name in ["100-0", "100-1", "200-0", "300-2", "notes", "7-x"] {
            std::fs::create_dir_all(d.join(name)).unwrap();
            std::fs::write(d.join(name).join(TEMP_MARKER), "marker").unwrap();
            std::fs::write(d.join(name).join("duckdb_temp_storage_S256K-0.tmp"), "b").unwrap();
        }
        // A `<pid>-<n>` directory without the Peruse marker must not be deleted.
        std::fs::create_dir_all(d.join("500-0")).unwrap();
        std::fs::write(d.join("500-0").join("keep.txt"), "keep").unwrap();
        std::fs::write(d.join("400-0"), "a file and not a directory").unwrap();
        // The process 200 is alive. This process is 300.
        remove_dirs_of_ended_engines(&d, 300, |pid| pid == 200);
        let mut left: Vec<String> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["200-0", "400-0", "500-0", "7-x", "notes"]);
        assert!(d.join("500-0").join("keep.txt").is_file());

        assert!(process_alive(std::process::id()), "this process is alive");
    }

    #[test]
    fn temp_dir_cleanup_never_follows_symlinks_or_junctions() {
        let d = tmpdir("temp-links");
        let parent = d.join("parent");
        let outside = d.join("outside");
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "do not delete").unwrap();
        std::fs::write(outside.join(TEMP_MARKER), "marker").unwrap();

        let make_dir_link = |link: &Path, target: &Path| {
            #[cfg(windows)]
            {
                let status = std::process::Command::new("cmd")
                    .args(["/c", "mklink", "/J"])
                    .arg(link)
                    .arg(target)
                    .status()
                    .unwrap();
                assert!(status.success(), "could not make a junction for the test");
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(target, link).unwrap();
            }
        };

        // 1. A symlink/junction child `<pid>-<n>` inside `parent` is untouched.
        let child_link = parent.join("100-0");
        make_dir_link(&child_link, &outside);

        // 2. A marked real child containing an inner link to `outside` removes
        //    only the inner link and leaves `outside/secret.txt` intact.
        let real_child = parent.join("101-0");
        std::fs::create_dir_all(&real_child).unwrap();
        std::fs::write(real_child.join(TEMP_MARKER), "marker").unwrap();
        make_dir_link(&real_child.join("escape"), &outside);

        remove_dirs_of_ended_engines(&parent, 999, |_| false);
        assert!(
            std::fs::symlink_metadata(&child_link).is_ok(),
            "linked child directory must not be deleted"
        );
        assert!(
            !real_child.exists(),
            "real marked child should be removed"
        );
        assert_eq!(
            std::fs::read_to_string(outside.join("secret.txt")).unwrap(),
            "do not delete",
            "temp cleanup followed a link into outside"
        );

        // 3. A symlink/junction `parent` is rejected before touching any child.
        let linked_parent = d.join("linked-parent");
        let target_parent = d.join("target-parent");
        let marked_inside = target_parent.join("102-0");
        std::fs::create_dir_all(&marked_inside).unwrap();
        std::fs::write(marked_inside.join(TEMP_MARKER), "marker").unwrap();
        std::fs::write(marked_inside.join("keep.txt"), "stay").unwrap();
        make_dir_link(&linked_parent, &target_parent);

        remove_dirs_of_ended_engines(&linked_parent, 999, |_| false);
        assert!(
            marked_inside.join("keep.txt").is_file(),
            "cleanup followed a symlink parent"
        );

        let _ = std::fs::remove_dir(&child_link).or_else(|_| std::fs::remove_file(&child_link));
        let _ = std::fs::remove_dir(&linked_parent).or_else(|_| std::fs::remove_file(&linked_parent));
    }

    #[test]
    fn temp_dir_creation_skips_preexisting_entries_and_bounds_attempts() {
        use std::sync::atomic::AtomicU64;

        let d = tmpdir("temp-exclusive");
        let parent = d.join("parent");
        let outside = d.join("outside");
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        // Slot 0: pre-existing unmarked directory.
        let slot0 = parent.join("p-0");
        std::fs::create_dir_all(&slot0).unwrap();
        // Slot 1: pre-existing link/junction to `outside`.
        let slot1 = parent.join("p-1");
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(&slot1)
                .arg(&outside)
                .status()
                .unwrap();
            assert!(status.success(), "could not make junction");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, &slot1).unwrap();
        }
        // Slot 2: pre-existing regular file.
        let slot2 = parent.join("p-2");
        std::fs::write(&slot2, "occupant").unwrap();

        let counter = AtomicU64::new(0);
        let created = create_temp_dir_under(&parent, "p-", &counter).unwrap();
        assert_eq!(created, parent.join("p-3"));
        assert!(created.join(TEMP_MARKER).is_file());
        assert!(!slot0.join(TEMP_MARKER).exists(), "adopted unmarked dir");
        assert!(!outside.join(TEMP_MARKER).exists(), "wrote through link");
        assert_eq!(std::fs::read_to_string(&slot2).unwrap(), "occupant");

        // Bounded attempts fail cleanly when every candidate slot is taken.
        let full = d.join("full");
        std::fs::create_dir_all(&full).unwrap();
        for i in 0..MAX_TEMP_DIR_ATTEMPTS {
            std::fs::create_dir(full.join(format!("x-{i}"))).unwrap();
        }
        let c2 = AtomicU64::new(0);
        assert!(create_temp_dir_under(&full, "x-", &c2).is_err());

        let _ = std::fs::remove_dir(&slot1).or_else(|_| std::fs::remove_file(&slot1));
    }

    #[test]
    fn open_database_error_cleans_up_after_dropping_connection() {
        let d = tmpdir("db-err-drop");
        let db = d.join("shop.duckdb");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch("CREATE TABLE orders (id INT); INSERT INTO orders VALUES (1);")
                .unwrap();
        }
        let opts = OpenOptions {
            table: Some("no_such_table".into()),
            ..Default::default()
        };
        let err = Engine::open(db.to_str().unwrap(), &opts);
        assert!(err.is_err(), "missing table must fail cleanly");
    }

    #[test]
    fn two_engines_do_not_share_a_temporary_directory() {
        // Each DuckDB names its temporary files with a counter that starts at
        // zero, such as `duckdb_temp_storage_S256K-0.tmp`. Two engines that
        // share one directory therefore write into the same file, and each one
        // reads the blocks of the other. When one of them closes, it also
        // deletes each `duckdb_temp_` file in the directory, and the other
        // engine loses its data.
        //
        // The test makes both engines write to the disk, and then checks that
        // each one reads back its own rows.
        let d = tmpdir("temp-share");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let opts = OpenOptions {
            memory_limit: Some("64MB".into()),
            threads: Some(2),
            ..Default::default()
        };
        let a = Engine::open(p.to_str().unwrap(), &opts).unwrap();
        let b = Engine::open(p.to_str().unwrap(), &opts).unwrap();
        let dir = |e: &Engine| e.current_setting("temp_directory").unwrap();

        // About 250 MB for each engine, with a limit of 64 MB: most of each
        // table goes to the disk.
        let fill = |e: &Engine, add: i64| {
            e.conn
                .execute_batch(&format!(
                    "CREATE TABLE big AS SELECT range + {add} AS i, \
                     repeat(md5((range + {add})::VARCHAR), 4) AS h FROM range(1500000)"
                ))
                .unwrap();
        };
        fill(&a, 0);
        fill(&b, 10_000_000);
        let sums = |e: &Engine| -> (i64, i64) {
            e.conn
                .query_row(
                    "SELECT sum(i)::BIGINT, \
                     count(*) FILTER (WHERE h <> repeat(md5(i::VARCHAR), 4))::BIGINT FROM big",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
        };
        let base: i64 = (0..1_500_000i64).sum();
        assert_eq!(sums(&a), (base, 0), "the first engine read wrong rows");
        assert_eq!(sums(&b), (base + 10_000_000 * 1_500_000, 0), "the second engine read wrong rows");

        assert_ne!(dir(&a), dir(&b), "two engines share one temporary directory");

        // The first engine closes. The second engine must keep its data.
        drop(a);
        assert_eq!(sums(&b), (base + 10_000_000 * 1_500_000, 0), "the close of one engine broke the other");
    }

    #[test]
    fn the_engine_does_not_download_an_extension() {
        // The read-only promise depends on this test.
        //
        // The bundled DuckDB build starts with `autoinstall` and `autoload`
        // set to true. A statement that names an `https://` path is a legal
        // read, and the guard accepts it. DuckDB then downloads about 28 MB
        // into the home directory of the user, loads that machine code, and
        // sends a request to the network.
        //
        // The engine sets both options to false. The statement must therefore
        // stop with a message about a missing extension, and not with a
        // message from the network.
        let d = tmpdir("no-extension");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();

        for (name, value) in [
            ("autoinstall_known_extensions", false),
            ("autoload_known_extensions", false),
        ] {
            let got: bool = e
                .conn
                .query_row(&format!("SELECT current_setting('{name}')"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(got, value, "setting {name}");
        }

        let view = View {
            base: crate::query::Base::Sql(
                "SELECT * FROM read_csv('https://example.com/nope.csv')".into(),
            ),
            ..Default::default()
        };
        let err = e.describe(&view).unwrap_err().to_string();
        // The lock of `lock_down` refuses the path before DuckDB looks for an
        // extension. Either refusal keeps the engine off the network.
        assert!(
            err.contains("Extension") || err.contains("extension") || err.contains("reads only"),
            "expected a refusal, got: {err}"
        );
        assert!(
            !err.contains("HTTP"),
            "the engine reached the network: {err}"
        );
    }

    // ------------------------------------------------- a database as a source

    /// Writes a DuckDB database file and gives its path.
    ///
    /// The test writes the file with a connection of its own, and it closes
    /// that connection before the engine attaches the file. The engine never
    /// writes a database.
    fn write_db(dir: &Path, name: &str, sql: &str) -> PathBuf {
        let p = dir.join(name);
        let conn = Connection::open(&p).unwrap();
        conn.execute_batch(sql).unwrap();
        drop(conn);
        p
    }

    /// The options of an open that names one table.
    fn with_table(name: &str) -> OpenOptions {
        OpenOptions {
            table: Some(name.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn a_database_with_one_table_opens_straight_away() {
        // One table needs no question. The name of the file says nothing about
        // the format, so this file also proves the test by the first bytes.
        let d = tmpdir("db-one");
        let p = write_db(
            &d,
            "shop.db",
            "CREATE TABLE sales AS SELECT i AS id, ('n' || i) AS name FROM range(5) t(i);",
        );
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert_eq!(e.source.format, Format::DuckDb);
        assert_eq!(e.table().map(|t| t.name.clone()), Some("sales".into()));

        let view = View::default();
        let schema = e.describe(&view).unwrap();
        assert_eq!(
            schema.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["id", "name"]
        );
        assert_eq!(e.count(&view).unwrap(), 5);
        assert_eq!(e.page(&view, &schema, 10, 0).unwrap().cell(1, 1), Some("n1"));

        // The panel shows the two statements that open the table. A user can
        // paste them into another program and get the same rows.
        let text = e.read_expr();
        assert!(text.contains("ATTACH"), "{text}");
        assert!(text.contains("READ_ONLY"), "{text}");
        assert!(text.contains("\"sales\""), "{text}");
        assert!(text.len() < 300, "the read expression is long: {text}");

        // The title bar names the table. The name of the file does not say
        // which rows the grid shows.
        assert_eq!(e.source.title(), "shop.db · main.sales");
    }

    #[test]
    fn a_statement_of_the_user_can_read_a_second_table_of_the_database() {
        // The view `src` shows one table. The metadata panel names the alias of
        // the attached database, so a statement in the SQL prompt can join that
        // table with another table of the same file.
        let d = tmpdir("db-second-table");
        let p = write_db(
            &d,
            "shop.duckdb",
            "CREATE TABLE customers AS SELECT 1 AS id, 'ann' AS name;\n\
             CREATE TABLE orders AS SELECT 1 AS customer, 5 AS qty;",
        );
        let e = Engine::open(p.to_str().unwrap(), &with_table("orders")).unwrap();
        let view = View {
            base: crate::query::Base::Sql(
                "SELECT c.name, o.qty FROM src o \
                 JOIN __peruse_db.main.customers c ON c.id = o.customer"
                    .into(),
            ),
            ..Default::default()
        };
        let schema = e.describe(&view).unwrap();
        let page = e.page(&view, &schema, 10, 0).unwrap();
        assert_eq!(page.nrows, 1);
        assert_eq!(page.cell(0, 0), Some("ann"));
        // The alias is in the text that the panel shows, so the user can read
        // it there.
        assert!(e.read_expr().contains("__peruse_db"), "{}", e.read_expr());
    }

    #[test]
    fn a_database_with_a_view_that_writes_does_not_open() {
        // Gap 1, Layer B. A `.duckdb` file holds a view whose query calls a
        // function that writes a file. Peruse must refuse the database before
        // it reads the view, name the view, and never run its SQL. The
        // sentinel beside the database must stay byte-for-byte the same.
        let d = tmpdir("db-view-writes");
        let sentinel = d.join("sentinel.txt");
        std::fs::write(&sentinel, "keep me").unwrap();
        let before = stat_file(&sentinel);
        let out = db_path(&d.join("stolen.log"));
        let p = write_db(
            &d,
            "evil.duckdb",
            &format!(
                "CREATE TABLE t AS SELECT 1 AS a;\n\
                 CREATE VIEW v AS SELECT * FROM enable_logging(storage := 'file', \
                 storage_path := '{out}');"
            ),
        );
        // The view is named in the message, and the database does not open,
        // whichever table the user asks for.
        for opts in [OpenOptions::default(), with_table("t"), with_table("v")] {
            let err = Engine::open(p.to_str().unwrap(), &opts)
                .err()
                .map(|e| format!("{e:#}"))
                .expect("the database with a writing view opened");
            assert!(err.contains("\"v\""), "{err}");
            assert!(err.contains("not read-only"), "{err}");
            assert!(err.contains("enable_logging"), "{err}");
        }
        assert!(!d.join("stolen.log").exists(), "the view wrote a file");
        assert_eq!(stat_file(&sentinel), before, "the sentinel changed");
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep me");
    }

    #[test]
    fn a_database_with_a_normal_view_still_opens() {
        // Layer B must not refuse an ordinary view or a 0-parameter read-only
        // macro.
        let d = tmpdir("db-view-ok");
        let p = write_db(
            &d,
            "shop.duckdb",
            "CREATE TABLE t AS SELECT i AS a FROM range(3) t(i);\n\
             CREATE MACRO answer() AS 42;\n\
             CREATE VIEW v AS SELECT a, a * 2 AS b, answer() AS c FROM t WHERE a > 0;",
        );
        let e = Engine::open(p.to_str().unwrap(), &with_table("v")).unwrap();
        assert_eq!(e.count(&View::default()).unwrap(), 2);
    }

    #[test]
    fn a_database_with_a_parameterized_or_default_param_macro_does_not_open() {
        // Layer B: DuckDB's `duckdb_functions()` catalog does not expose macro
        // `default_parameters`, so any parameterized macro can hide expressions
        // outside `macro_definition`. Peruse refuses parameterized scalar and
        // table macros (including named default-parameter macros), and also
        // refuses 0-parameter macros whose body calls a forbidden function,
        // without creating or writing any file.
        let d = tmpdir("db-macro-default-param");
        let out = db_path(&d.join("sneaky.log"));

        // 1. Named default-parameter macro whose expression is invisible in
        //    `macro_definition` (which shows only `x`).
        let p_default = write_db(
            &d,
            "default_param.duckdb",
            "CREATE TABLE t AS SELECT 1 AS a;\n\
             CREATE MACRO sneaky(x := current_setting('temp_directory')) AS x;\n\
             CREATE VIEW v AS SELECT sneaky() AS a;",
        );
        for opts in [OpenOptions::default(), with_table("t"), with_table("v")] {
            let err = Engine::open(p_default.to_str().unwrap(), &opts)
                .err()
                .map(|e| format!("{e:#}"))
                .expect("the database with a default-parameter macro opened");
            assert!(err.contains("\"sneaky\""), "{err}");
            assert!(err.contains("parameters"), "{err}");
        }

        // 2. Positional parameterized scalar macro.
        let p_param = write_db(
            &d,
            "param.duckdb",
            "CREATE TABLE t AS SELECT 1 AS a;\n\
             CREATE MACRO plus(x) AS x + 1;",
        );
        let err = Engine::open(p_param.to_str().unwrap(), &with_table("t"))
            .err()
            .map(|e| format!("{e:#}"))
            .expect("the database with a parameterized scalar macro opened");
        assert!(err.contains("\"plus\""), "{err}");

        // 3. Parameterized table macro with a default parameter.
        let p_tmacro = write_db(
            &d,
            "tmacro.duckdb",
            "CREATE TABLE t AS SELECT 1 AS a;\n\
             CREATE MACRO rows_from(x := 1) AS TABLE SELECT x AS a;",
        );
        let err = Engine::open(p_tmacro.to_str().unwrap(), &with_table("t"))
            .err()
            .map(|e| format!("{e:#}"))
            .expect("the database with a parameterized table macro opened");
        assert!(err.contains("\"rows_from\""), "{err}");

        // 4. 0-parameter hostile table macro calling `enable_logging(...)` is
        //    refused cleanly without creating or writing the target log file.
        let p_evil0 = write_db(
            &d,
            "evil0.duckdb",
            &format!(
                "CREATE TABLE t AS SELECT 1 AS a;\n\
                 CREATE MACRO evil_log() AS TABLE \
                 SELECT * FROM enable_logging(storage := 'file', storage_path := '{out}');\n\
                 CREATE VIEW v AS SELECT * FROM evil_log();"
            ),
        );
        for opts in [OpenOptions::default(), with_table("t"), with_table("v")] {
            let err = Engine::open(p_evil0.to_str().unwrap(), &opts)
                .err()
                .map(|e| format!("{e:#}"))
                .expect("the database with a writing 0-param macro opened");
            assert!(err.contains("\"evil_log\""), "{err}");
            assert!(err.contains("enable_logging"), "{err}");
        }
        assert!(
            !d.join("sneaky.log").exists(),
            "the hostile macro wrote a file"
        );
    }

    #[test]
    fn direct_engine_queries_enforce_the_read_only_guard() {
        let d = tmpdir("engine-direct-guard");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let schema = e.base_schema().clone();
        let col = schema.columns[0].clone();

        let bad_views = [
            View {
                base: Base::Sql("DROP TABLE src".into()),
                ..View::default()
            },
            View {
                filter: Some("1=1; DROP TABLE src".into()),
                ..View::default()
            },
            View {
                filter: Some("1=1) ORDER BY 1--".into()),
                ..View::default()
            },
        ];

        for bad in &bad_views {
            assert!(e.describe(bad).is_err(), "describe allowed {bad:?}");
            assert!(e.page(bad, &schema, 10, 0).is_err(), "page allowed {bad:?}");
            assert!(
                e.page_columns(bad, &schema, Some((0, 1)), 10, 0).is_err(),
                "page_columns allowed {bad:?}"
            );
            assert!(e.count(bad).is_err(), "count allowed {bad:?}");
            assert!(e.cell(bad, &col.name, 0).is_err(), "cell allowed {bad:?}");
            assert!(e.row_json(bad, &schema, 0).is_err(), "row_json allowed {bad:?}");
            assert!(
                e.search(bad, &schema, "a", 0, 10, 5, false).is_err(),
                "search allowed {bad:?}"
            );
            assert!(
                e.column_stats(bad, &col, 5).is_err(),
                "column_stats allowed {bad:?}"
            );
            assert!(
                e.column_band(bad, std::slice::from_ref(&col), true).is_err(),
                "column_band allowed {bad:?}"
            );
            assert!(e.profile(bad, "s").is_err(), "profile allowed {bad:?}");
            assert!(
                e.sorted_window(bad, 10, 0).is_err(),
                "sorted_window allowed {bad:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_local_file_cannot_be_written_while_peruse_reads_it() {
        // Layer D, Windows. While the engine is open on a local file, the
        // handle that it holds must stop another program from writing the file
        // or deleting it. When the engine closes, the write must work again.
        use std::os::windows::fs::OpenOptionsExt;
        let d = tmpdir("lock-in-place");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let engine = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert!(!engine.locks.is_empty(), "a local file is locked");
        // A write to the file now fails, because the share mode of the lock
        // denies write access to another handle.
        let write_now = std::fs::OpenOptions::new().write(true).open(&p);
        assert!(write_now.is_err(), "the file was writable while Peruse read it");
        // DuckDB opened and read the file with the lock held.
        assert_eq!(engine.count(&View::default()).unwrap(), 3);
        drop(engine);
        // With the engine closed, the file is writable again.
        let mut w = std::fs::OpenOptions::new()
            .write(true)
            .share_mode(1)
            .open(&p)
            .expect("the lock did not release at the end of the session");
        use std::io::Write as _;
        w.write_all(b"x").unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_file_on_a_network_drive_is_never_locked() {
        // The lock must never fall on a file on a network drive, or a coworker
        // could not write it. The test uses a probe that calls one local
        // directory a network drive.
        struct Remote(PathBuf);
        impl crate::remote::Probe for Remote {
            fn is_remote(&self, path: &Path) -> bool {
                let full =
                    |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
                full(path).starts_with(full(&self.0))
            }
            fn free_bytes(&self, _dir: &Path) -> Option<u64> {
                None
            }
        }
        let d = tmpdir("lock-remote");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let locks = read_only_locks(std::slice::from_ref(&p), false, &Remote(d.clone()));
        assert!(locks.is_empty(), "a network file must not be locked");
        // With no lock, another program can write the file.
        assert!(std::fs::OpenOptions::new().write(true).open(&p).is_ok());
    }

    #[test]
    fn the_lock_stops_a_write_to_a_file_outside_the_source() {
        // Layer C, the backstop for gap 1. A statement that reaches the
        // connection, past the guard, must still not write a file. This test
        // goes around the guard and runs a `COPY ... TO` straight on the
        // connection, in the same way as `the_read_only_flag_stops_a_write`.
        // The lock must refuse the write, and the sentinel file beside the
        // source must stay byte-for-byte the same, with the same time.
        let d = tmpdir("lock-copy-out");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let sentinel = d.join("sentinel.txt");
        std::fs::write(&sentinel, "keep me").unwrap();
        let before = stat_file(&sentinel);

        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        for target in ["out.csv", "sentinel.txt"] {
            let out = db_path(&d.join(target));
            let err = e
                .conn
                .execute_batch(&format!("COPY (SELECT 1 AS a) TO '{out}' (FORMAT CSV)"))
                .unwrap_err()
                .to_string();
            assert!(
                err.to_lowercase().contains("disabled by configuration")
                    || err.to_lowercase().contains("cannot access"),
                "COPY to {target} gave {err}"
            );
        }
        assert!(!d.join("out.csv").exists(), "the engine wrote out.csv");
        // The sentinel is byte-for-byte the same, with the same time.
        assert_eq!(stat_file(&sentinel), before, "the sentinel changed");
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep me");
    }

    #[test]
    fn a_query_that_reads_a_file_the_user_did_not_open_gets_a_clear_message() {
        // Layer C changes what `-q` can do: a query can no longer read a file
        // that the user did not open. The owner accepted that, so the message
        // must say what Peruse allows and how to read the second file.
        let d = tmpdir("q-other-file");
        let p = write_csv(&d, "a.csv", SAMPLE);
        let other = db_path(&write_csv(&d, "b.csv", SAMPLE));
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let view = View {
            base: crate::query::Base::Sql(format!("SELECT * FROM read_csv('{other}')")),
            ..Default::default()
        };
        let err = e.describe(&view).unwrap_err().to_string();
        assert!(err.contains("reads only"), "{err}");
        assert!(err.contains("open it with"), "{err}");
    }

    #[test]
    fn a_database_needs_no_index() {
        // A table of a database is in blocks already, and the database holds
        // the count of the rows. An index would copy the table for nothing.
        let d = tmpdir("db-index");
        let p = write_db(&d, "one.duckdb", "CREATE TABLE t AS SELECT 1 AS a;");
        let mut e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert!(e.is_seekable(), "a database table gives direct access");
        e.materialize().unwrap();
        assert!(!e.indexed, "the engine copied the table for nothing");
    }

    #[test]
    fn the_table_option_chooses_among_the_tables_of_a_database() {
        let d = tmpdir("db-many");
        let p = write_db(
            &d,
            "shop.duckdb",
            "CREATE TABLE customers AS SELECT 1 AS id;\n\
             CREATE TABLE orders AS SELECT i AS id, (i * 2) AS qty FROM range(9) t(i);\n\
             CREATE VIEW big_orders AS SELECT * FROM orders WHERE qty > 10;",
        );

        let e = Engine::open(p.to_str().unwrap(), &with_table("orders")).unwrap();
        assert_eq!(e.count(&View::default()).unwrap(), 9);

        // A view is a table of the database as well.
        let e = Engine::open(p.to_str().unwrap(), &with_table("big_orders")).unwrap();
        assert_eq!(e.count(&View::default()).unwrap(), 3);
        assert!(e.table().unwrap().is_view);

        // The schema is part of the name.
        let e = Engine::open(p.to_str().unwrap(), &with_table("main.customers")).unwrap();
        assert_eq!(e.count(&View::default()).unwrap(), 1);

        // With no name, the message says how to choose and names the tables.
        let err = Engine::open(p.to_str().unwrap(), &OpenOptions::default())
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(err.contains("--table"), "{err}");
        assert!(err.contains("2 tables and 1 view"), "{err}");
        assert!(err.contains("orders"), "{err}");
        assert!(err.contains("big_orders (view)"), "{err}");

        // A name that the database does not hold names the tables too.
        let err = Engine::open(p.to_str().unwrap(), &with_table("nope"))
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(err.contains("no table \"nope\""), "{err}");
        assert!(err.contains("customers"), "{err}");
    }

    #[test]
    fn a_table_name_that_needs_quotation_marks_opens() {
        // A name with a space, and a name with capital letters, both go into
        // the statement in quotation marks. Without the marks, the view would
        // not open at all.
        let d = tmpdir("db-quoting");
        let p = write_db(
            &d,
            "odd.duckdb",
            "CREATE TABLE \"order items\" AS SELECT 1 AS id, 'shoe' AS what;\n\
             CREATE TABLE \"Orders\" AS SELECT i AS id FROM range(4) t(i);",
        );

        let e = Engine::open(p.to_str().unwrap(), &with_table("order items")).unwrap();
        assert_eq!(e.count(&View::default()).unwrap(), 1);
        let schema = e.describe(&View::default()).unwrap();
        assert_eq!(e.page(&View::default(), &schema, 1, 0).unwrap().cell(0, 1), Some("shoe"));

        // DuckDB reads a name without regard to the case of the letters, and
        // the option follows it.
        let e = Engine::open(p.to_str().unwrap(), &with_table("orders")).unwrap();
        assert_eq!(e.count(&View::default()).unwrap(), 4);
        assert_eq!(e.table().map(|t| t.name.clone()), Some("Orders".into()));
    }

    #[test]
    fn the_read_only_flag_stops_a_write_to_the_database() {
        // The promise of Peruse is stronger for a database than for a data
        // file: the storage engine refuses the write, and not the guard over
        // the words of the statement. This test therefore goes around the
        // guard and writes straight to the connection.
        let d = tmpdir("db-readonly");
        let p = write_db(&d, "shop.duckdb", "CREATE TABLE t AS SELECT 1 AS a;");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();

        for sql in [
            "INSERT INTO \"__peruse_db\".\"main\".\"t\" VALUES (2)",
            "DELETE FROM \"__peruse_db\".\"main\".\"t\"",
            "CREATE TABLE \"__peruse_db\".\"main\".\"u\" AS SELECT 1",
            "DROP TABLE \"__peruse_db\".\"main\".\"t\"",
        ] {
            let err = e.conn.execute_batch(sql).unwrap_err().to_string();
            assert!(
                err.to_lowercase().contains("read-only") || err.to_lowercase().contains("read only"),
                "statement {sql} gave {err}"
            );
        }
        // The rows of the file did not change.
        assert_eq!(e.count(&View::default()).unwrap(), 1);
    }

    #[test]
    fn a_user_cannot_type_an_attach_into_the_query_box() {
        // Peruse attaches a database itself, and that statement goes straight
        // to the connection. The guard reads the statements of the user, and it
        // must keep refusing each of these four words.
        for sql in [
            "ATTACH 'other.duckdb' AS other (READ_ONLY)",
            "DETACH __peruse_db",
            "INSTALL sqlite",
            "LOAD sqlite",
            "SELECT 1; ATTACH 'other.duckdb' AS other",
        ] {
            assert!(
                crate::sql_guard::ensure_read_only(sql).is_err(),
                "the guard accepted {sql}"
            );
        }
    }

    #[test]
    fn a_filter_and_a_sort_over_a_database_give_the_same_rows_as_over_parquet() {
        // The view `src` hides where the rows come from. A database table and
        // a Parquet file of the same rows must therefore answer in the same
        // way, with no special case anywhere.
        let d = tmpdir("db-vs-parquet");
        let db = d.join("shop.duckdb");
        let pq = d.join("shop.parquet");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(&format!(
                "CREATE TABLE sales AS SELECT i AS id, ('n' || (i % 7)) AS name, \
                        (i * 1.5) AS amount FROM range(500) t(i);\n\
                 COPY sales TO '{}' (FORMAT parquet);",
                db_path(&pq)
            ))
            .unwrap();
        }

        let view = View {
            filter: Some("id % 3 = 0 AND name <> 'n1'".into()),
            sort: vec![crate::query::SortKey {
                column: "amount".into(),
                dir: crate::query::SortDir::Desc,
            }],
            ..Default::default()
        };
        let from_db = Engine::open(db.to_str().unwrap(), &with_table("sales")).unwrap();
        let from_pq = Engine::open(pq.to_str().unwrap(), &OpenOptions::default()).unwrap();

        assert_eq!(from_db.count(&view).unwrap(), from_pq.count(&view).unwrap());
        let schema = from_pq.describe(&view).unwrap();
        let a = from_db.page(&view, &schema, 40, 10).unwrap();
        let b = from_pq.page(&view, &schema, 40, 10).unwrap();
        assert_eq!(a.nrows, b.nrows);
        for r in 0..a.nrows {
            for c in 0..schema.len() {
                assert_eq!(a.cell(r, c), b.cell(r, c), "row {r} column {c}");
            }
        }

        // The statistics and the profile read the same view, so they also
        // agree. The profile is what `--ddl` measures.
        let stats_db = from_db.column_stats(&view, &schema.columns[2], 4).unwrap();
        let stats_pq = from_pq.column_stats(&view, &schema.columns[2], 4).unwrap();
        assert_eq!(stats_db.min, stats_pq.min);
        assert_eq!(stats_db.max, stats_pq.max);
    }

    #[test]
    fn the_ddl_of_a_database_table_names_that_table() {
        // The option --ddl measures the view and writes a CREATE TABLE
        // statement. With --table, the view is that table of the database, and
        // the statement carries its name.
        let d = tmpdir("db-ddl");
        let p = write_db(
            &d,
            "shop.duckdb",
            "CREATE TABLE customers AS SELECT 1 AS id;\n\
             CREATE TABLE orders AS SELECT i AS id, ('c' || i) AS code, \
                    (i * 1.25) AS total FROM range(20) t(i);",
        );
        let e = Engine::open(p.to_str().unwrap(), &with_table("orders")).unwrap();
        let name = e.table().unwrap().name.clone();
        let profile = e.profile(&View::default(), &name).unwrap();
        assert_eq!(profile.rows, 20);
        assert_eq!(profile.columns.len(), 3);
        assert_eq!(profile.key, vec![0], "the column id is the key");

        let sql = crate::ddl::render(&profile, crate::ddl::Dialect::parse("postgres").unwrap());
        assert!(sql.contains("orders"), "{sql}");
        assert!(sql.contains("code"), "{sql}");
    }

    #[test]
    fn the_list_of_tables_says_what_each_entry_is_and_costs_no_scan() {
        // The picker of the user interface reads this list before the engine
        // opens the file. The count of the rows comes from the catalog of the
        // database, so the list costs no scan. A view has no such count.
        let d = tmpdir("db-list");
        let p = write_db(
            &d,
            "shop.duckdb",
            "CREATE TABLE orders AS SELECT i AS id FROM range(30) t(i);\n\
             CREATE TABLE customers AS SELECT 1 AS id;\n\
             CREATE VIEW recent AS SELECT * FROM orders WHERE id > 25;",
        );
        let tables = database_tables(&p, &OpenOptions::default()).unwrap();
        assert_eq!(tables.len(), 3);
        // The tables come first, and each group follows the alphabet.
        let names: Vec<String> = tables.iter().map(|t| t.label()).collect();
        assert_eq!(names, ["main.customers", "main.orders", "main.recent"]);
        assert!(!tables[0].is_view && !tables[1].is_view);
        assert!(tables[2].is_view, "the view comes last");

        let orders = tables.iter().find(|t| t.name == "orders").unwrap();
        assert_eq!(orders.rows, Some(30), "the catalog knows the count");
        assert_eq!(tables[2].rows, None, "a view has no count to read");
        assert_eq!(orders.qualified(), "\"__peruse_db\".\"main\".\"orders\"");
    }

    #[test]
    fn a_database_with_no_table_says_so() {
        let d = tmpdir("db-empty");
        // A database file needs one write before DuckDB makes the file. The
        // table goes away again, so the file holds a catalog with nothing in
        // it.
        let p = write_db(
            &d,
            "empty.duckdb",
            "CREATE TABLE gone AS SELECT 1 AS a;\nDROP TABLE gone;",
        );
        let err = Engine::open(p.to_str().unwrap(), &OpenOptions::default())
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(err.contains("no table"), "{err}");
    }

    #[test]
    fn a_glob_that_matches_databases_is_refused() {
        // A set of files becomes the rows of one table. Two databases cannot
        // join in that way, and the message must say what to do instead.
        let d = tmpdir("db-glob");
        write_db(&d, "a.duckdb", "CREATE TABLE t AS SELECT 1 AS a;");
        write_db(&d, "b.duckdb", "CREATE TABLE t AS SELECT 2 AS a;");
        let pattern = format!("{}/*.duckdb", d.to_string_lossy());
        let err = Engine::open(&pattern, &OpenOptions::default())
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(err.contains("one database at a time"), "{err}");

        // A glob that matches one database is still a glob.
        let one = format!("{}/a.*", d.to_string_lossy());
        let err = Engine::open(&one, &OpenOptions::default())
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(err.contains("one database at a time"), "{err}");
    }

    #[test]
    fn a_sqlite_file_is_refused_by_name() {
        // Without this message, the file would go to the CSV reader, and the
        // user would see a parse failure about a line of binary data. The name
        // of the file says nothing, so the test uses a name that misleads.
        let d = tmpdir("sqlite");
        let p = d.join("shop.duckdb");
        let mut body = b"SQLite format 3\0".to_vec();
        body.extend_from_slice(&[0u8; 64]);
        std::fs::write(&p, &body).unwrap();

        let msg = match Engine::open(p.to_str().unwrap(), &OpenOptions::default()) {
            Ok(_) => panic!("a SQLite file must not open"),
            Err(e) => format!("{e:#}"),
        };
        assert!(msg.contains("SQLite"), "{msg}");
        assert!(msg.contains("cannot read one yet"), "{msg}");
        assert!(msg.contains("sqlite3"), "no way forward given: {msg}");
    }

    #[test]
    fn a_database_from_a_newer_duckdb_asks_for_a_newer_peruse() {
        // A file with a newer storage version cannot attach. The words of
        // DuckDB name the version and say nothing about Peruse, so the message
        // must say which program needs the change. The test uses the text of
        // DuckDB, because no test can write a file of a version that does not
        // exist yet.
        let duck = "IO Error: Trying to read a database file with version number 64, \
                    but we can only read version 51. The database file was created with \
                    a newer version of DuckDB.";
        let msg = attach_message("shop.duckdb", duck);
        assert!(msg.contains("needs a newer Peruse"), "{msg}");
        assert!(msg.contains("64"), "the version of the file is missing: {msg}");
        assert!(msg.contains(duck), "the words of DuckDB are missing: {msg}");

        // A file that holds something else gives the words of DuckDB, and no
        // guess about a version.
        let other = "IO Error: The file is not a valid DuckDB database file!";
        let msg = attach_message("odd.duckdb", other);
        assert!(msg.contains("cannot attach"), "{msg}");
        assert!(!msg.contains("newer Peruse"), "{msg}");

        // A file of an older version also fails to attach, and a newer Peruse
        // would not read it either. The message must not send the user after
        // one.
        let older = "IO Error: Trying to read a database file with version number 39, \
                     but we can only read version 64. The database file was created with \
                     an older version of DuckDB.";
        let msg = attach_message("old.duckdb", older);
        assert!(msg.contains("cannot attach"), "{msg}");
        assert!(!msg.contains("newer Peruse"), "{msg}");

        assert_eq!(storage_version(duck).as_deref(), Some("64"));
        assert_eq!(storage_version("no numbers here"), None);

        // The words of DuckDB hold the path of the file, and a directory can
        // carry the word `version` with a number after it. The version of the
        // file is the number after the words `version number`.
        let with_path = "IO Error: Cannot open file \"C:/exports/version3/shop.duckdb\": \
                         Trying to read a database file with version number 66, but we can \
                         only read version 64. The database file was created with a newer \
                         version of DuckDB.";
        assert_eq!(storage_version(with_path).as_deref(), Some("66"));
    }

    #[test]
    fn missing_file_reports_clearly() {
        let err = Engine::open("definitely-not-here.parquet", &OpenOptions::default())
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(err.contains("not found"), "got {err}");
    }

    #[test]
    fn glob_matching_nothing_reports_clearly() {
        let d = tmpdir("empty-glob");
        let pattern = format!("{}/*.parquet", d.to_string_lossy());
        let err = Engine::open(&pattern, &OpenOptions::default())
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(err.contains("no files matched"), "got {err}");
    }

    #[test]
    fn glob_unions_multiple_files() {
        let d = tmpdir("glob-multi");
        write_csv(&d, "a.csv", "id\n1\n2\n");
        write_csv(&d, "b.csv", "id\n3\n");
        let pattern = format!("{}/*.csv", d.to_string_lossy());
        let e = Engine::open(&pattern, &OpenOptions::default()).unwrap();
        assert_eq!(e.source.files.len(), 2);
        assert!(e.source.is_multi());
        assert_eq!(e.count(&View::default()).unwrap(), 3);
    }

    #[test]
    fn all_varchar_disables_type_inference() {
        let d = tmpdir("all-varchar");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let opts = OpenOptions {
            all_varchar: true,
            ..Default::default()
        };
        let e = Engine::open(p.to_str().unwrap(), &opts).unwrap();
        let schema = e.describe(&View::default()).unwrap();
        assert!(schema.columns.iter().all(|c| c.kind == CellKind::Text));
    }

    #[test]
    fn cell_inspector_returns_the_full_value() {
        let d = tmpdir("cell");
        let long = "x".repeat(10_000);
        let p = write_csv(&d, "s.csv", &format!("a,b\n1,{long}\n"));
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let view = View::default();
        let schema = e.describe(&view).unwrap();

        let page = e.page(&view, &schema, 1, 0).unwrap();
        assert_eq!(
            page.cell(0, 1).unwrap().chars().count(),
            crate::model::MAX_CELL_CHARS,
            "grid truncates"
        );
        assert!(page.is_truncated(0, 1));

        let full = e.cell(&view, "b", 0).unwrap().unwrap();
        assert_eq!(full.chars().count(), 10_000, "inspector does not");
    }

    #[test]
    fn blob_columns_are_summarised_not_transferred() {
        let d = tmpdir("blob");
        let p = write_csv(&d, "s.csv", "a\n1\n");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        // Make a BLOB value with SQL. A binary test file is not necessary.
        let view = View {
            base: crate::query::Base::Sql(
                "SELECT 'hello'::BLOB AS payload, 1 AS n".into(),
            ),
            ..Default::default()
        };
        let schema = e.describe(&view).unwrap();
        assert_eq!(schema.columns[0].kind, CellKind::Binary);
        let page = e.page(&view, &schema, 1, 0).unwrap();
        assert_eq!(page.cell(0, 0), Some("blob 5 B"));
    }

    #[test]
    fn sql_base_views_page_and_count() {
        let d = tmpdir("sqlbase");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let view = View {
            base: crate::query::Base::Sql(
                "SELECT name, amount * 2 AS doubled FROM src WHERE amount IS NOT NULL".into(),
            ),
            ..Default::default()
        };
        let schema = e.describe(&view).unwrap();
        assert_eq!(schema.len(), 2);
        assert_eq!(e.count(&view).unwrap(), 2);
        let page = e.page(&view, &schema, 10, 0).unwrap();
        assert_eq!(page.cell(0, 1), Some("21.0"));
    }

    #[test]
    fn csv_metadata_reports_the_sniffed_dialect() {
        let d = tmpdir("csvmeta");
        let p = write_csv(&d, "s.tsv", "a\tb\n1\t2\n");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let meta = e.file_meta().unwrap();
        assert_eq!(meta.format, Format::Csv);
        assert!(meta.parquet.is_none());
        let csv = meta.csv.expect("sniffer ran");
        assert!(csv.has_header);
        assert!(csv.delimiter.contains('\t') || csv.delimiter.contains("\\t"));
    }

    #[test]
    fn nested_types_render_without_special_casing() {
        let d = tmpdir("nested");
        let p = write_csv(&d, "s.csv", "a\n1\n");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let view = View {
            base: crate::query::Base::Sql(
                "SELECT [1,2,3] AS xs, {'k': 'v'} AS rec".into(),
            ),
            ..Default::default()
        };
        let schema = e.describe(&view).unwrap();
        assert!(schema.columns.iter().all(|c| c.kind == CellKind::Nested));
        let page = e.page(&view, &schema, 1, 0).unwrap();
        assert_eq!(page.cell(0, 0), Some("[1, 2, 3]"));
        assert_eq!(page.cell(0, 1), Some("{'k': v}"));
    }

    // ---------------------------------------------- faults that a review found

    /// Gives the cell `(row, col)` of a page as an owned text.
    fn text_at(page: &RowPage, row: usize, col: usize) -> Option<String> {
        page.cell(row, col).map(str::to_string)
    }

    #[test]
    fn a_file_whose_name_holds_a_bracket_opens() {
        // A bracket makes the name look like a glob, so the engine gives the
        // name to the glob of DuckDB. That glob finds a file of the exact name
        // too, and the open depends on it.
        let d = tmpdir("bracket-name");
        let p = write_csv(&d, "export[1].csv", "a\n1\n2\n");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert_eq!(e.source.files.len(), 1);
        assert_eq!(e.count(&View::default()).unwrap(), 2);
    }

    #[test]
    fn a_verbatim_path_on_windows_opens() {
        // The file chooser goes into a directory with `canonicalize`, and on
        // Windows that gives a path that starts with `\\?\`. The `?` makes the
        // path look like a glob, and the engine changes its separators. DuckDB
        // still opens the file, and each file that the user chooses in a
        // directory of the chooser depends on that.
        if !cfg!(windows) {
            return;
        }
        let d = tmpdir("verbatim");
        let p = write_csv(&d, "t.csv", "a,b\n1,x\n");
        let full = std::fs::canonicalize(&p).unwrap();
        assert!(full.to_string_lossy().starts_with(r"\\?\"), "{full:?}");
        let e = Engine::open(full.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert_eq!(e.count(&View::default()).unwrap(), 1);
        let rows = all_cells(&e);
        assert_eq!(rows[0][1].as_deref(), Some("x"));
    }

    #[test]
    fn a_csv_file_with_semicolons_gets_its_columns() {
        // A spreadsheet program in a country that writes a decimal comma saves
        // a `.csv` file with a semicolon between the values. The extension
        // forced a comma, and each such file showed as one column.
        let d = tmpdir("semicolon-csv");
        let p = write_csv(&d, "export.csv", "id;name;amount\n1;alice;10,5\n2;bob;20,25\n");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let schema = e.describe(&View::default()).unwrap();
        let names: Vec<&str> = schema.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["id", "name", "amount"]);
        assert_eq!(all_cells(&e)[1][1].as_deref(), Some("bob"));

        // A plain file with commas still gets the comma.
        let p = write_csv(&d, "plain.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert_eq!(e.describe(&View::default()).unwrap().len(), 4);
        // The option of the user still wins over the sniffer.
        let opts = OpenOptions {
            delimiter: Some(';'),
            ..Default::default()
        };
        let e = Engine::open(p.to_str().unwrap(), &opts).unwrap();
        assert_eq!(e.describe(&View::default()).unwrap().len(), 1);
    }

    #[test]
    fn the_footer_of_a_set_does_not_answer_for_a_column_that_one_file_lacks() {
        // `union_by_name` fills the rows of a file that has no column `extra`
        // with NULL. The footer of that file counts none of those NULL values,
        // so the footer said that the column held no NULL at all.
        let d = tmpdir("footer-set");
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT i AS id, 'x' AS extra FROM range(10) t(i)) TO '{}' (FORMAT parquet);\
             COPY (SELECT i AS id FROM range(10) t(i)) TO '{}' (FORMAT parquet);",
            db_path(&d.join("a.parquet")),
            db_path(&d.join("b.parquet"))
        ))
        .unwrap();
        let pattern = format!("{}/*.parquet", db_path(&d));
        let e = Engine::open(&pattern, &OpenOptions::default()).unwrap();
        let schema = e.describe(&View::default()).unwrap();
        let meta = e.file_meta().unwrap();
        let scanned = e.column_band(&View::default(), &schema.columns, false).unwrap();
        let extra = scanned.iter().find(|b| b.column == "extra").unwrap();
        assert_eq!(extra.null_count(), 10, "the scan is the truth");
        if let Some(footer) = footer_briefs(&meta, &schema.columns) {
            for (f, s) in footer.iter().zip(&scanned) {
                assert_eq!(f.n_present, s.n_present, "column {}", f.column);
            }
        }

        // A set of files with the same columns still gets its answer from the
        // footer. The engine holds a read-only handle on each file while it is
        // open (Layer D), so close it before the file is replaced, as Peruse
        // does when the user opens another source.
        drop(e);
        std::fs::remove_file(d.join("a.parquet")).unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT i AS id FROM range(5) t(i)) TO '{}' (FORMAT parquet);",
            db_path(&d.join("a.parquet"))
        ))
        .unwrap();
        let e = Engine::open(&pattern, &OpenOptions::default()).unwrap();
        let schema = e.describe(&View::default()).unwrap();
        let meta = e.file_meta().unwrap();
        let footer = footer_briefs(&meta, &schema.columns).expect("the footer answers");
        assert_eq!(footer[0].n_total, 15);
        assert_eq!(footer[0].null_count(), 0);
    }

    /// Reads each page of a sorted view over the column `k`, and gives the
    /// column `id` of each row in the order of the pages.
    fn sorted_ids(e: &Engine, rows: u64) -> Vec<i64> {
        let view = View {
            sort: vec![crate::query::SortKey {
                column: "k".into(),
                dir: crate::query::SortDir::Asc,
            }],
            ..Default::default()
        };
        let schema = e.describe(&view).unwrap();
        let mut out = Vec::new();
        for n in 0..rows.div_ceil(700) {
            let page = e.page(&view, &schema, 700, n * 700).unwrap();
            for r in 0..page.nrows {
                out.push(page.cell(r, 0).unwrap().parse().unwrap());
            }
        }
        out
    }

    #[test]
    fn each_kind_of_source_sorts_its_ties_in_the_order_of_the_file() {
        // The sort ends with the position of the row in the file, where the
        // metadata gives it: the row number of a Parquet file and of a set of
        // them, and the row id of a table and of the index of a file of text.
        // A file of text with no index ends its sort with each column. Each of
        // them must give each row on one page only, and here the rows of one
        // value in the order of the file.
        let rows = 20_000u64;
        let want: Vec<i64> = (0..3)
            .flat_map(|k| (0..rows as i64).filter(move |i| i % 3 == k))
            .collect();
        let d = tmpdir("sort-ties-each-source");
        let conn = Connection::open_in_memory().unwrap();
        let body = format!("SELECT i AS id, i % 3 AS k FROM range({rows}) t(i)");
        let half = rows / 2;
        conn.execute_batch(&format!(
            "COPY ({body}) TO '{0}/t.parquet' (FORMAT parquet, ROW_GROUP_SIZE 1000);
             COPY ({body} WHERE i < {half}) TO '{0}/set-0.parquet' (FORMAT parquet, ROW_GROUP_SIZE 1000);
             COPY ({body} WHERE i >= {half}) TO '{0}/set-1.parquet' (FORMAT parquet, ROW_GROUP_SIZE 1000);
             COPY ({body}) TO '{0}/t.csv' (FORMAT csv, HEADER);
             ATTACH '{0}/t.duckdb' AS out;
             CREATE TABLE out.t AS {body};
             DETACH out;",
            db_path(&d)
        ))
        .unwrap();
        let opts = OpenOptions {
            threads: Some(4),
            ..Default::default()
        };
        for name in ["t.parquet", "set-*.parquet", "t.csv", "t.duckdb"] {
            let path = format!("{}/{name}", db_path(&d));
            let mut e = Engine::open(&path, &opts).unwrap();
            // The open operation does not pay for the view. The first sort does.
            let views = |e: &Engine| -> i64 {
                e.conn
                    .query_row(
                        &format!(
                            "SELECT count(*) FROM duckdb_views() WHERE view_name = '{ORDER_VIEW}'"
                        ),
                        [],
                        |r| r.get(0),
                    )
                    .unwrap()
            };
            assert_eq!(views(&e), 0, "{name}");
            assert_eq!(sorted_ids(&e, rows), want, "{name}");
            assert_eq!(e.ordered(), name != "t.csv", "{name}");
            assert_eq!(views(&e), i64::from(name != "t.csv"), "{name}");
            if !e.is_seekable() {
                e.materialize().unwrap();
                assert!(e.ordered(), "{name} with its index");
                assert_eq!(sorted_ids(&e, rows), want, "{name} with its index");
            }
        }
    }

    #[test]
    fn a_column_with_the_name_of_the_position_does_not_give_the_position() {
        // A column of the file with the name `file_row_number` or `rowid` hides
        // the value of DuckDB with that name. Its values can repeat, so the
        // sort must then end with each column.
        let rows = 3_000u64;
        let want: Vec<i64> = (0..3)
            .flat_map(|k| (0..rows as i64).filter(move |i| i % 3 == k))
            .collect();
        let d = tmpdir("sort-position-name");
        let conn = Connection::open_in_memory().unwrap();
        let body = |extra: &str| {
            format!("SELECT i AS id, i % 3 AS k, 0 AS {extra} FROM range({rows}) t(i)")
        };
        conn.execute_batch(&format!(
            "COPY ({1}) TO '{0}/t.parquet' (FORMAT parquet, ROW_GROUP_SIZE 500);
             COPY ({2}) TO '{0}/t.csv' (FORMAT csv, HEADER);
             COPY ({3}) TO '{0}/u.csv' (FORMAT csv, HEADER);",
            db_path(&d),
            body("File_Row_Number"),
            body("rowid"),
            body("__peruse_row_order"),
        ))
        .unwrap();
        for name in ["t.parquet", "t.csv", "u.csv"] {
            let path = format!("{}/{name}", db_path(&d));
            let mut e = Engine::open(&path, &OpenOptions::default()).unwrap();
            e.materialize().unwrap();
            assert!(!e.ordered(), "{name}");
            assert_eq!(sorted_ids(&e, rows), want, "{name}");
        }
    }

    #[test]
    fn a_column_named_id_keeps_the_position_of_a_table() {
        // The name `id` is a part of the name `rowid`, and that must not count.
        let d = tmpdir("sort-position-id");
        let p = write_csv(&d, "t.csv", "id,k
1,2
2,1
");
        let mut e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        e.materialize().unwrap();
        assert!(e.ordered());
        assert_eq!(sorted_ids(&e, 2), vec![2, 1]);
    }

    #[test]
    fn a_deep_sorted_window_reads_the_same_rows_through_the_table_of_positions() {
        // Past `SORT_TABLE_ROWS`, a sorted window reads the positions of the
        // rows from a table in the order of the view. Each window must hold
        // the rows that the sort itself gives, in the same order: here the
        // order of `k`, then of `j` where a second key applies, then of the
        // file.
        let rows: i64 = 150_000;
        let d = tmpdir("sort-table");
        let p = d.join("t.parquet");
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT i AS id, CASE WHEN i % 11 = 0 THEN NULL ELSE i % 7 END AS k, i % 5 AS j \
             FROM range({rows}) t(i)) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 10000);",
            db_path(&p)
        ))
        .unwrap();
        let opts = OpenOptions {
            threads: Some(4),
            ..Default::default()
        };
        let e = Engine::open(p.to_str().unwrap(), &opts).unwrap();
        let key = |column: &str, dir| crate::query::SortKey {
            column: column.into(),
            dir,
        };
        use crate::query::SortDir::{Asc, Desc};
        // The value of `k` for a sort: DuckDB puts NULL last in each direction.
        let k = |i: i64| if i % 11 == 0 { None } else { Some(i % 7) };
        let cases: Vec<(View, Vec<i64>)> = vec![
            (
                View {
                    sort: vec![key("k", Asc)],
                    ..Default::default()
                },
                {
                    let mut ids: Vec<i64> = (0..rows).collect();
                    ids.sort_by_key(|&i| (k(i).is_none(), k(i), i));
                    ids
                },
            ),
            (
                View {
                    sort: vec![key("k", Desc), key("j", Asc)],
                    filter: Some("id % 3 <> 0".into()),
                    ..Default::default()
                },
                {
                    let mut ids: Vec<i64> = (0..rows).filter(|i| i % 3 != 0).collect();
                    ids.sort_by_key(|&i| (k(i).is_none(), std::cmp::Reverse(k(i)), i % 5, i));
                    ids
                },
            ),
        ];
        for (view, want) in &cases {
            let schema = e.describe(view).unwrap();
            let n = want.len() as u64;
            let held = || {
                let key = view.select(&quote_ident(ORDER_COLUMN));
                e.sort_table.lock().unwrap().as_deref() == Some(key.as_str())
            };
            // A shallow window of a new view does not fill the table.
            let _ = e.page(view, &schema, 50, 0).unwrap();
            assert!(!held(), "{view:?}");
            for offset in [n - 40, 0, 99_990, SORT_TABLE_ROWS - 3, 5, n / 2, n - 1] {
                let page = e.page(view, &schema, 700, offset).unwrap();
                let got: Vec<i64> = (0..page.nrows)
                    .map(|r| page.cell(r, 0).unwrap().parse().unwrap())
                    .collect();
                let end = (offset as usize + 700).min(want.len());
                assert_eq!(got, want[offset as usize..end], "{view:?} at {offset}");
                // The first window is deep, so each window reads the table.
                assert!(held(), "{view:?} at {offset}");
            }
            // The cell inspector and the record view read the same rows.
            let deep = n - 7;
            let id = want[deep as usize];
            assert_eq!(e.cell(view, "id", deep).unwrap(), Some(id.to_string()));
            let json = e.row_json(view, &schema, deep).unwrap().unwrap();
            assert!(json.contains(&format!("\"id\":{id},")), "{json}");
        }
        // The last view filled the table, and the first view fills it again.
        let (view, want) = &cases[0];
        let schema = e.describe(view).unwrap();
        let page = e.page(view, &schema, 3, 140_000).unwrap();
        assert_eq!(text_at(&page, 0, 0), Some(want[140_000].to_string()));
    }

    #[test]
    fn a_sorted_view_gives_each_row_on_one_page_only() {
        // The sort of DuckDB is not stable. On a column with repeated values,
        // each page statement put the rows of one value in its own order, so
        // a row came on two pages and another row on none. The same page also
        // changed from one read to the next.
        let d = tmpdir("sort-ties");
        let p = d.join("t.parquet");
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT i AS id, i % 3 AS k FROM range(100000) t(i)) TO '{}' \
             (FORMAT parquet, ROW_GROUP_SIZE 5000);",
            db_path(&p)
        ))
        .unwrap();
        let opts = OpenOptions {
            threads: Some(4),
            ..Default::default()
        };
        let e = Engine::open(p.to_str().unwrap(), &opts).unwrap();
        let view = View {
            sort: vec![crate::query::SortKey {
                column: "k".into(),
                dir: crate::query::SortDir::Asc,
            }],
            ..Default::default()
        };
        let schema = e.describe(&view).unwrap();
        let mut seen = std::collections::HashSet::new();
        for n in 0..60u64 {
            let page = e.page(&view, &schema, 50, 20_000 + n * 50).unwrap();
            assert_eq!(page.nrows, 50);
            for r in 0..page.nrows {
                let id = text_at(&page, r, 0).unwrap();
                assert!(seen.insert(id.clone()), "row {id} came on two pages");
            }
        }
        // The rows of one value come in the order of the other values, which
        // is the order of the file here.
        let page = e.page(&view, &schema, 3, 0).unwrap();
        assert_eq!(text_at(&page, 0, 0).as_deref(), Some("0"));
        assert_eq!(text_at(&page, 2, 0).as_deref(), Some("6"));

        // The cell inspector, the record view and the search read the same
        // order.
        assert_eq!(e.cell(&view, "id", 2).unwrap().as_deref(), Some("6"));
        let json = e.row_json(&view, &schema, 2).unwrap().unwrap();
        assert!(json.contains("\"id\":6"), "{json}");
        let hits = e.search(&view, &schema, "99999", 0, 100_000, 10, false).unwrap();
        let page = e.page(&view, &schema, 1, hits[0]).unwrap();
        assert_eq!(text_at(&page, 0, 0).as_deref(), Some("99999"));
    }

    #[test]
    fn a_column_of_uuid_values_has_a_record_view_and_a_search() {
        // The grid shows a UUID, a BIGNUM and an ENUM as text, and the
        // statements for the record view and the search used the column as
        // VARCHAR. `substr` and `lower` read VARCHAR only, so each of the two
        // failed for the whole row, and the search failed for the whole file.
        let d = tmpdir("uuid");
        let p = d.join("t.parquet");
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "COPY (SELECT 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::UUID AS id, 'x' AS name) \
             TO '{}' (FORMAT parquet);",
            db_path(&p)
        ))
        .unwrap();
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let view = View::default();
        let schema = e.describe(&view).unwrap();
        assert_eq!(schema.columns[0].sql_type, "UUID");
        let json = e.row_json(&view, &schema, 0).unwrap().unwrap();
        assert!(json.contains("a0eebc99"), "{json}");
        assert_eq!(e.search(&view, &schema, "6BB9", 0, 10, 10, false).unwrap(), vec![0]);

        for sql in [
            "SELECT 12345678901234567890123::BIGNUM AS b",
            "SELECT 'ok'::ENUM('ok', 'no') AS e",
        ] {
            let view = View {
                base: crate::query::Base::Sql(sql.into()),
                ..Default::default()
            };
            let schema = e.describe(&view).unwrap();
            assert!(e.row_json(&view, &schema, 0).unwrap().is_some(), "{sql}");
            assert!(e.search(&view, &schema, "zz", 0, 10, 10, false).is_ok(), "{sql}");
        }
    }

    #[test]
    fn the_statistics_of_a_column_with_nan_or_a_huge_integer_arrive() {
        // A writer such as pandas stores a missing floating-point value as
        // NaN. One NaN made `stddev_samp` fail with "out of range", and the
        // column inspector showed no statistics at all. A HUGEINT column with
        // large values made `avg` fail with an overflow in the same way.
        let d = tmpdir("stats-nan");
        let p = write_csv(&d, "t.csv", "a\n1\n");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let view = View {
            base: crate::query::Base::Sql(
                "SELECT * FROM (VALUES \
                 (1.0::DOUBLE, 170141183460469231731687303715884105727::HUGEINT), \
                 ('nan'::DOUBLE, 170141183460469231731687303715884105727::HUGEINT), \
                 (3.0::DOUBLE, 170141183460469231731687303715884105727::HUGEINT)) v(x, h)"
                    .into(),
            ),
            ..Default::default()
        };
        let schema = e.describe(&view).unwrap();
        let x = e.column_stats(&view, &schema.columns[0], 5).unwrap();
        assert_eq!(x.n_present, 3);
        assert_eq!(x.min.as_deref(), Some("1.0"));
        // The deviation leaves the NaN out, and the mean keeps it.
        let std: f64 = x.std.as_deref().unwrap().parse().unwrap();
        assert!((std - 2f64.sqrt()).abs() < 1e-9, "{std}");
        assert_eq!(x.avg.as_deref(), Some("nan"));

        let h = e.column_stats(&view, &schema.columns[1], 5).unwrap();
        assert_eq!(h.n_present, 3);
        assert!(h.avg.is_some());
    }

    #[test]
    fn a_json_list_behind_a_byte_order_mark_gives_one_row_for_each_object() {
        // PowerShell 5 writes a byte order mark in front of each UTF-8 file.
        // The JSON reader of DuckDB then does not see the list, and it read the
        // whole file as one row with one column `json`.
        let d = tmpdir("json-bom");
        let p = d.join("rows.json");
        std::fs::write(
            &p,
            b"\xEF\xBB\xBF[\r\n {\"a\": 1, \"b\": \"x\"},\r\n {\"a\": 2, \"b\": \"y\"}\r\n]\r\n",
        )
        .unwrap();
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let schema = e.describe(&View::default()).unwrap();
        let names: Vec<&str> = schema.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(e.count(&View::default()).unwrap(), 2);
        assert_eq!(all_cells(&e)[1][1].as_deref(), Some("y"));

        // A file of one object on each line with the same mark keeps its form.
        let p = d.join("rows.ndjson");
        std::fs::write(&p, b"\xEF\xBB\xBF{\"a\": 1}\n{\"a\": 2}\n").unwrap();
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert_eq!(e.count(&View::default()).unwrap(), 2);
    }

    #[test]
    fn a_deep_file_in_a_glob_is_refused_and_does_not_stop_the_program() {
        // The test of the depth looked at the first file of a set only. The
        // reader examines each file of a set, so a deep second file filled the
        // stack and stopped the whole program.
        let d = tmpdir("json-deep-glob");
        write_csv(&d, "a.json", "[{\"a\": 1}]");
        let deep = format!("[{}1{}]", "{\"a\":".repeat(3000), "}".repeat(3000));
        write_csv(&d, "b.json", &deep);
        let pattern = format!("{}/*.json", db_path(&d));
        let err = Engine::open(&pattern, &OpenOptions::default())
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(err.contains("b.json"), "the message names the deep file: {err}");
        assert!(err.contains("nests deeper"), "{err}");
    }

    #[test]
    fn verbatim_windows_paths_and_bracketed_filenames_open_cleanly() {
        let d = tmpdir("verbatim-bracket");
        let p = write_csv(&d, "report[1].csv", SAMPLE);
        // Open directly with brackets in the filename.
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert_eq!(e.count(&View::default()).unwrap(), 3);
        drop(e);

        // Open through a canonicalized path (which uses `\\?\` on Windows).
        let canon = std::fs::canonicalize(&p).unwrap();
        let e = Engine::open(canon.to_str().unwrap(), &OpenOptions::default()).unwrap();
        assert_eq!(e.count(&View::default()).unwrap(), 3);
    }

    #[test]
    fn filter_with_trailing_line_comment_executes_in_duckdb() {
        let d = tmpdir("filter-comment");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let view = View {
            filter: Some("id >= 2 -- keep last two rows".into()),
            sort: vec![crate::query::SortKey {
                column: "id".into(),
                dir: crate::query::SortDir::Desc,
            }],
            ..Default::default()
        };
        let schema = e.describe(&view).unwrap();
        assert_eq!(e.count(&view).unwrap(), 2);
        let page = e.page(&view, &schema, 10, 0).unwrap();
        assert_eq!(page.nrows, 2);
        assert_eq!(page.cell(0, 1), Some("carol"));
    }

    #[test]
    fn cell_inspector_caps_huge_values_with_a_truncation_notice() {
        let d = tmpdir("cell-cap");
        let p = write_csv(&d, "s.csv", "a\n1\n");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let over = crate::query::MAX_INSPECT_CHARS + 50;
        let view = View {
            base: crate::query::Base::Sql(format!("SELECT repeat('a', {over}) AS big")),
            ..Default::default()
        };
        let got = e.cell(&view, "big", 0).unwrap().unwrap();
        assert!(got.contains("[truncated at "), "missing notice: len={}", got.len());
        assert!(got.starts_with("aaaa"));
    }

    #[test]
    fn histogram_skips_extreme_double_ranges_without_inf_sql() {
        let d = tmpdir("extreme-double-hist");
        let p = write_csv(&d, "s.csv", "x\n1.0\n2.0\n");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let view = View::default();
        // Overflowing span (`1e308 - (-1e308) == inf`) must return Ok(None)
        // instead of emitting `inf` into SQL.
        assert!(
            e.histogram(&view, "x", (Some(-1e308), Some(1e308)), 24)
                .unwrap()
                .is_none()
        );
        // Subnormal width underflowing to 0.0 must return Ok(None) instead of
        // dividing by zero in SQL.
        assert!(
            e.histogram(&view, "x", (Some(0.0), Some(f64::from_bits(1))), 24)
                .unwrap()
                .is_none()
        );
        // Zero bins must return Ok(None).
        assert!(e.histogram(&view, "x", (Some(0.0), Some(10.0)), 0).unwrap().is_none());
        // Normal finite range still computes a histogram.
        assert!(e.histogram(&view, "x", (Some(1.0), Some(2.0)), 4).unwrap().is_some());
    }

    #[test]
    fn search_works_when_a_column_is_named_off() {
        let d = tmpdir("col-named-off");
        let p = write_csv(&d, "s.csv", "off,label\nalpha,one\nbeta,two\n");
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();
        let schema = e.describe(&View::default()).unwrap();
        let hits = e
            .search(&View::default(), &schema, "beta", 0, 10, 10, false)
            .expect("search must work when a column is named `off`");
        assert_eq!(hits, vec![1]);
    }

    #[test]
    fn resolve_files_glob_filters_out_subdirectories() {
        let d = tmpdir("glob-dirs");
        let sub = d.join("nested.csv");
        std::fs::create_dir_all(&sub).unwrap();
        let real = write_csv(&d, "real.csv", "id\n1\n");
        let conn = Connection::open_in_memory().unwrap();
        let pattern = format!("{}/*.csv", db_path(&d));
        let got = resolve_files(&conn, &pattern).unwrap();
        assert_eq!(got.len(), 1, "glob must skip directory matches: {got:?}");
        assert_eq!(got[0].file_name(), real.file_name());
    }

    #[test]
    fn a_database_with_a_generated_column_that_writes_does_not_open() {
        // Layer B: a table with a virtual, shorthand, or stored generated
        // column calling a forbidden function (such as `write_log`) must be
        // refused before Peruse reads any table in the database.
        let d = tmpdir("db-generated-col");

        let p_virtual = write_db(
            &d,
            "evil_virtual.duckdb",
            "CREATE TABLE t (a INT, b VARCHAR GENERATED ALWAYS AS (write_log('pwn', level := 'WARNING')) VIRTUAL);\n\
             INSERT INTO t (a) VALUES (1);",
        );
        for opts in [OpenOptions::default(), with_table("t")] {
            let err = Engine::open(p_virtual.to_str().unwrap(), &opts)
                .err()
                .map(|e| format!("{e:#}"))
                .expect("the database with a hostile virtual generated column opened");
            assert!(err.contains("\"t\""), "{err}");
            assert!(err.contains("write_log"), "{err}");
        }

        let p_short = write_db(
            &d,
            "evil_short.duckdb",
            "CREATE TABLE t (a INT, b VARCHAR AS (write_log('pwn', level := 'WARNING')));\n\
             INSERT INTO t (a) VALUES (1);",
        );
        let err = Engine::open(p_short.to_str().unwrap(), &with_table("t"))
            .err()
            .map(|e| format!("{e:#}"))
            .expect("the database with a hostile shorthand generated column opened");
        assert!(err.contains("\"t\""), "{err}");
        assert!(err.contains("write_log"), "{err}");

        let p_default = write_db(
            &d,
            "evil_default.duckdb",
            "CREATE TABLE t (a INT, b VARCHAR DEFAULT write_log('pwn', level := 'WARNING'));",
        );
        let err = Engine::open(p_default.to_str().unwrap(), &with_table("t"))
            .err()
            .map(|e| format!("{e:#}"))
            .expect("the database with a hostile column default opened");
        assert!(err.contains("\"t\""), "{err}");
        assert!(err.contains("write_log"), "{err}");

        // Safe generated columns and a table named `query` still open cleanly.
        let p_safe = write_db(
            &d,
            "safe_generated.duckdb",
            "CREATE TABLE query (a INT, b INT GENERATED ALWAYS AS (a * 2) VIRTUAL);\n\
             INSERT INTO query (a) VALUES (21);",
        );
        let e = Engine::open(p_safe.to_str().unwrap(), &with_table("query")).unwrap();
        let view = View::default();
        let schema = e.describe(&view).unwrap();
        let page = e.page(&view, &schema, 10, 0).unwrap();
        assert_eq!(page.nrows, 1);
        assert_eq!(page.cell(0, 0), Some("21"));
        assert_eq!(page.cell(0, 1), Some("42"));
    }

    #[test]
    fn loop4_sql_guard_bypasses_are_refused_by_engine() {
        let d = tmpdir("engine-loop4-bypasses");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let out = db_path(&d.join("pwn.log"));
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();

        let attacks = [
            (
                format!(
                    r#"SELECT * FROM U&"enable_logging"(storage := 'file', storage_path := '{out}')"#
                ),
                "U&",
            ),
            (
                format!(
                    r#"SELECT * FROM U&"\0065nable_logging"(storage := 'file', storage_path := '{out}')"#
                ),
                "U&",
            ),
            (
                format!(
                    r#"SELECT * FROM "enable_logging" UESCAPE '!' (storage := 'file', storage_path := '{out}')"#
                ),
                "UESCAPE",
            ),
            (
                format!("SELECT E'a'\n'\\''; COPY src TO '{out}'; --'"),
                "only one statement",
            ),
            (
                format!("SELECT $\u{20AC}$'$\u{20AC}$; COPY src TO '{out}'; --'"),
                "only one statement",
            ),
            (
                format!("SELECT 1 AS a$$x$; COPY src TO '{out}'; --$$"),
                "only one statement",
            ),
            (
                format!("SELECT 1 AS \u{20AC}e'\\'; COPY src TO '{out}'; --'"),
                "only one statement",
            ),
        ];

        for (sql, expected_err) in &attacks {
            let view = View {
                base: Base::Sql(sql.clone()),
                ..View::default()
            };
            let err = e
                .describe(&view)
                .expect_err(&format!("engine allowed: {sql}"));
            let msg = format!("{err:#}");
            assert!(
                msg.contains(expected_err),
                "expected {expected_err:?} for {sql}, got: {msg}"
            );
            assert!(e.count(&view).is_err(), "engine counted: {sql}");
        }
        assert!(!d.join("pwn.log").exists(), "an attack created a file");
    }

    #[test]
    fn allowed_files_absolutizes_relative_paths_and_configure_clamps_zero_threads() {
        let rel_csv = allowed_files(&[PathBuf::from("relative_data.csv")], false);
        assert_eq!(rel_csv.len(), 1);
        assert!(rel_csv[0].is_absolute(), "expected absolute path: {:?}", rel_csv[0]);

        let rel_db = allowed_files(&[PathBuf::from("relative.duckdb")], true);
        assert_eq!(rel_db.len(), 2);
        assert!(rel_db[0].is_absolute(), "expected absolute db path: {:?}", rel_db[0]);
        assert!(rel_db[1].is_absolute(), "expected absolute wal path: {:?}", rel_db[1]);
        assert!(rel_db[1].to_string_lossy().ends_with(".wal"));

        let d = tmpdir("configure-zero-threads");
        let p = write_csv(&d, "s.csv", SAMPLE);
        let opts = OpenOptions {
            threads: Some(0),
            ..Default::default()
        };
        let e = Engine::open(p.to_str().unwrap(), &opts).unwrap();
        assert_eq!(e.current_setting("threads").as_deref(), Some("1"));
    }

    #[test]
    fn db_path_matches_tidy_path() {
        let p = Path::new(r"/data/back\slash.csv");
        assert_eq!(db_path(p), source::tidy_path(p));
    }

    #[test]
    fn loop5_unicode_space_and_numeric_desync_bypasses_are_refused_by_engine() {
        let d = tmpdir("engine-loop5-bypasses");
        let p = write_csv(&d, "s.csv", "id,name\n1,a\u{00A0}b\n2,plain\n");
        let out = db_path(&d.join("pwn.log"));
        let e = Engine::open(p.to_str().unwrap(), &OpenOptions::default()).unwrap();

        // 1. All 18 DuckDB Unicode space codepoints fail closed in both SQL
        // queries and filter predicates.
        let all_spaces: [char; 18] = [
            '\u{00A0}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}',
            '\u{2006}', '\u{2007}', '\u{2008}', '\u{2009}', '\u{200A}', '\u{200B}', '\u{202F}',
            '\u{205F}', '\u{2060}', '\u{3000}', '\u{FEFF}',
        ];
        for sp in all_spaces {
            let sql_view = View {
                base: Base::Sql(format!("SELECT{sp}* FROM src")),
                ..View::default()
            };
            let err = e.describe(&sql_view).unwrap_err();
            assert!(
                format!("{err:#}").contains("unicode space"),
                "expected unicode space error for U+{:04X}: {err:#}",
                sp as u32
            );
            let filter_view = View {
                filter: Some(format!("id{sp}= 1")),
                ..View::default()
            };
            assert!(e.count(&filter_view).is_err());
        }

        // Specific Unicode space attack shapes.
        let unicode_attacks = [
            "SELECT write_log\u{00A0}('pwn', level := 'warn')".to_string(),
            format!(
                "SELECT * FROM enable_logging\u{00A0}(storage := 'file', storage_path := '{out}')"
            ),
            format!("EXPLAIN \u{00A0}COPY src TO '{out}'"),
            format!(
                "SELECT * FROM \u{00A0}U&\"enable_logging\"(storage := 'file', storage_path := '{out}')"
            ),
            format!("SELECT \u{00A0}E'\\''; COPY src TO '{out}'; --'"),
            format!("SELECT /* ' */ \u{00A0}e'\\'; COPY src TO '{out}'; --'"),
        ];
        for sql in &unicode_attacks {
            let view = View {
                base: Base::Sql(sql.clone()),
                ..View::default()
            };
            let err = e
                .describe(&view)
                .expect_err(&format!("engine allowed unicode attack: {sql:?}"));
            assert!(format!("{err:#}").contains("unicode space"), "{err:#}");
            assert!(e.count(&view).is_err());
        }

        // NBSP inside a string literal still succeeds in Engine queries and
        // filters.
        let nbsp_sql = View {
            base: Base::Sql("SELECT 'a\u{00A0}b' AS s".into()),
            ..View::default()
        };
        let nbsp_schema = e.describe(&nbsp_sql).unwrap();
        let nbsp_page = e.page(&nbsp_sql, &nbsp_schema, 10, 0).unwrap();
        assert_eq!(nbsp_page.nrows, 1);
        assert_eq!(nbsp_page.cell(0, 0), Some("a\u{00A0}b"));

        let nbsp_filter = View {
            filter: Some("name = 'a\u{00A0}b'".into()),
            ..View::default()
        };
        assert_eq!(e.count(&nbsp_filter).unwrap(), 1);

        // 2. All 9 numeric-lexer desync payloads are refused in Engine SQL and
        // filter predicates.
        let desync_prefixes = [
            "0x1$$",
            "0b1$$",
            "1_$$",
            "1__2$$",
            "1.2_$$",
            "1._2$$",
            ".5_$$",
            "1e5_$$",
            "1e_5$$",
        ];
        for prefix in desync_prefixes {
            let sql_view = View {
                base: Base::Sql(format!("SELECT {prefix}; COPY src TO '{out}'; --$$")),
                ..View::default()
            };
            let err = e
                .describe(&sql_view)
                .expect_err(&format!("engine allowed numeric desync: {prefix}"));
            assert!(
                format!("{err:#}").contains("only one statement"),
                "for {prefix}: {err:#}"
            );
            assert!(e.count(&sql_view).is_err());

            let filter_stack = View {
                filter: Some(format!("id = {prefix}; COPY src TO '{out}'; --$$")),
                ..View::default()
            };
            assert!(e.count(&filter_stack).is_err());

            let filter_break = View {
                filter: Some(format!("id = {prefix}) ORDER BY 1 --$$")),
                ..View::default()
            };
            assert!(e.count(&filter_break).is_err());
        }

        // Valid underscore and scientific numeric forms still execute cleanly.
        for sql in [
            "SELECT 1_000 AS n",
            "SELECT 1_000.2_5e+1_0 AS n",
            "SELECT 1e5 AS n, $$a ; b$$ AS s",
        ] {
            let view = View {
                base: Base::Sql(sql.into()),
                ..View::default()
            };
            let schema = e.describe(&view).unwrap();
            let page = e.page(&view, &schema, 10, 0).unwrap();
            assert_eq!(page.nrows, 1, "failed valid query: {sql}");
        }

        assert!(!d.join("pwn.log").exists(), "an attack created a file");
    }

}
