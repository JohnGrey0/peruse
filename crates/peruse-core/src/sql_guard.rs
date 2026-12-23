//! Makes sure that SQL from the user can read but cannot write.
//!
//! Peruse gives the user a promise: it does not change the data. Five layers
//! keep that promise, and each layer works alone. This module is Layer A, the
//! guard on the words of a statement from the user. The other layers are in
//! `engine.rs` and `cache.rs`. Refer to `docs/read-only-guard.md`.
//!
//! The guard rejects each statement that is not a plain query. It rejects the
//! statements that write, such as `COPY ... TO`, `EXPORT DATABASE`, `ATTACH`
//! and `INSTALL`, and it rejects a call to a function that writes a file,
//! changes the state, or runs SQL from a text value, such as `enable_logging`,
//! `enable_profiling` or `query`.
//!
//! This module removes the comments, the values in quotation marks and the
//! identifiers in quotation marks before it looks for a keyword. A column with
//! the true name `"update"`, or a value `'drop table'`, is therefore safe. The
//! clean-up agrees with the scanner of DuckDB for an escape string `E'...'` and
//! for a dollar value `$tag$ ... $tag$`, so a statement break cannot hide from
//! the guard.

use std::fmt;

/// The reason that the guard rejects a statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardError {
    /// The text holds no statement.
    Empty,
    /// The text holds more than one statement.
    MultipleStatements,
    /// The statement does not start with a keyword that only reads. The value
    /// is the first word.
    NotAQuery(String),
    /// A keyword that writes, or that changes the state, is in the statement.
    /// The value is that keyword.
    Forbidden(String),
    /// A value or an identifier starts with a quotation mark, but no quotation
    /// mark closes it.
    UnterminatedLiteral,
    /// A filter expression has a different number of `(` and `)` characters.
    /// Such an expression can close the condition that Peruse builds and
    /// change the remainder of the statement.
    UnbalancedParens,
}

impl fmt::Display for GuardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GuardError::Empty => write!(f, "empty query"),
            GuardError::MultipleStatements => {
                write!(f, "only one statement at a time (found a `;` separator)")
            }
            GuardError::NotAQuery(k) => write!(
                f,
                "`{k}` is not a query — Peruse is read-only, start with SELECT / WITH / FROM / DESCRIBE / SUMMARIZE"
            ),
            GuardError::Forbidden(k) => {
                write!(f, "`{k}` would modify data or state — Peruse is read-only")
            }
            GuardError::UnterminatedLiteral => write!(f, "unterminated string or quoted identifier"),
            GuardError::UnbalancedParens => {
                write!(f, "unbalanced parentheses — check the ( and ) in the filter")
            }
        }
    }
}

impl std::error::Error for GuardError {}

/// The first words that a statement can have. A statement that starts with one
/// of these words only reads.
const ALLOWED_LEADING: &[&str] = &[
    "SELECT",
    "WITH",
    "FROM",
    "DESCRIBE",
    "DESC",
    "SHOW",
    "SUMMARIZE",
    "EXPLAIN",
    "VALUES",
    "TABLE",
    "PIVOT",
    "UNPIVOT",
];

/// The functions that the guard refuses, each only when a `(` follows the name.
///
/// A keyword in [`FORBIDDEN_ANYWHERE`] cannot hide inside a value, because the
/// clean-up blanks each value first. A function is different: a user can call
/// one in a `FROM` part or in a `SELECT` part with no keyword at all, and some
/// functions of DuckDB write a file, change the state of the database, or run
/// SQL that comes from a text value. The list holds the name of each such
/// function.
///
/// The guard matches a name only when a `(` follows it, so a column with the
/// name `query` still passes. Refer to [`contains_forbidden_call`].
///
/// The list comes from the catalogue of DuckDB. The test
/// `every_catalogue_function_is_classified` reads `duckdb_functions()` and the
/// pragma list and fails when a later version of DuckDB adds a table function,
/// a table macro or a pragma that this module does not classify.
///
/// | Function | Why it is refused |
/// |---|---|
/// | `enable_logging`, `disable_logging`, `write_log` | Write a log file. |
/// | `enable_profiling`, `disable_profiling` | Write a profile file. |
/// | `checkpoint`, `force_checkpoint` | Write the pages of a database to the disk. |
/// | `truncate_duckdb_logs` | Change the state of the database. |
/// | `query`, `query_table` | Run SQL that comes from a text value. |
/// | `json_execute_serialized_sql` | Run SQL that comes from a text value. |
/// | `copy_database`, `import_database` | Write files, or run SQL from files. |
const FORBIDDEN_FUNCTIONS: &[&str] = &[
    "enable_logging",
    "disable_logging",
    "write_log",
    "enable_profiling",
    "disable_profiling",
    "checkpoint",
    "force_checkpoint",
    "truncate_duckdb_logs",
    "query",
    "query_table",
    "json_execute_serialized_sql",
    "copy_database",
    "import_database",
];

/// The keywords that must not occur in a statement, at any position.
///
/// A check of the first word alone is not sufficient. The statements
/// `WITH ... INSERT` and `EXPLAIN COPY ...` both start with an allowed word, but
/// both of them write.
const FORBIDDEN_ANYWHERE: &[&str] = &[
    "INSERT",
    "INTO",
    "UPDATE",
    "DELETE",
    "DROP",
    "CREATE",
    "ALTER",
    "TRUNCATE",
    "ATTACH",
    "DETACH",
    "COPY",
    "EXPORT",
    "IMPORT",
    "INSTALL",
    "LOAD",
    "VACUUM",
    "CHECKPOINT",
    "CALL",
    "SET",
    "RESET",
    "PRAGMA",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "TRANSACTION",
    "PREPARE",
    "EXECUTE",
    "DEALLOCATE",
    "GRANT",
    "REVOKE",
    "USE",
    "UESCAPE",
];

/// Removes the parts of a statement that can hold any text.
///
/// The function replaces each comment, each value in quotation marks and each
/// identifier in quotation marks. The structure of the statement stays, so a
/// search for a keyword is then safe.
///
/// The function gives the clean text. It also gives `true` when a semicolon
/// separates two statements that are not empty.
fn scrub(sql: &str) -> Result<(String, bool), GuardError> {
    let b: Vec<char> = sql.chars().collect();
    let mut out = String::with_capacity(b.len());
    let mut i = 0;
    let mut statements = 0usize;
    let mut current_has_content = false;

    while i < b.len() {
        let c = b[i];
        // DuckDB's `Parser::StripUnicodeSpaces` replaces 18 Unicode space
        // codepoints with ASCII spaces before lexing. Fail closed whenever any
        // appears outside string bodies, double-quoted identifiers, and
        // comments so they cannot split tokens or disguise keywords or calls.
        if is_duckdb_unicode_space(c) {
            return Err(GuardError::Forbidden("unicode space".into()));
        }
        // A comment that starts with -- and ends at the end of the line.
        // DuckDB ends the comment at a carriage return as well as at a line
        // feed, so the guard must end it at both. A guard that ended it at the
        // line feed alone would read `-- x\r; DROP TABLE t` as one comment,
        // but DuckDB would read a second statement after the carriage return.
        if c == '-' && i + 1 < b.len() && b[i + 1] == '-' {
            while i < b.len() && b[i] != '\n' && b[i] != '\r' {
                i += 1;
            }
            continue;
        }
        // A comment between /* and */. DuckDB nests these comments, so the
        // guard counts the depth. A guard that stopped at the first */ would
        // read `/* /* */ ... */` as a comment and then the text, but DuckDB
        // reads the whole span as one comment, and a keyword inside it would
        // then be hidden from one of the two and not the other.
        if c == '/' && i + 1 < b.len() && b[i + 1] == '*' {
            i += 2;
            let mut depth = 1;
            while i + 1 < b.len() && depth > 0 {
                if b[i] == '/' && b[i + 1] == '*' {
                    depth += 1;
                    i += 2;
                } else if b[i] == '*' && b[i + 1] == '/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                return Err(GuardError::UnterminatedLiteral);
            }
            out.push(' ');
            continue;
        }
        // An unquoted identifier, a Unicode-escaped identifier/string (`U&"..."`
        // or `U&'...'`), or an escape string (`E'...'` / `e'...'`) at an
        // identifier start.
        //
        // Checking `U&"` / `U&'` and `E'` before consuming a single-letter
        // identifier and consuming the whole unquoted identifier as one token
        // matches DuckDB's flex `scan.l` token boundaries:
        // - `$` inside an identifier (`a$$x$`, non-ASCII + `$$`) never triggers
        //   dollar quoting.
        // - A non-ASCII prefix before `e'...'` is one identifier followed by a
        //   plain string, never an escape string.
        // - `U&"` / `U&'` fails closed so Unicode escapes cannot disguise a
        //   forbidden function name.
        if is_ident_start(c) {
            if (c == 'u' || c == 'U')
                && i + 2 < b.len()
                && b[i + 1] == '&'
                && (b[i + 2] == '"' || b[i + 2] == '\'')
            {
                return Err(GuardError::Forbidden("U&".into()));
            }
            if (c == 'e' || c == 'E') && i + 1 < b.len() && b[i + 1] == '\'' {
                i = scan_single_quoted(&b, i + 1, true)?;
                out.push_str(" '' ");
                current_has_content = true;
                continue;
            }
            while i < b.len() && is_ident_cont(b[i]) {
                out.push(b[i]);
                i += 1;
            }
            current_has_content = true;
            continue;
        }
        // A numeric literal (`{integer}`, `{decimal}`, or `{real}`) matching
        // DuckDB 1.5.5's flex `scan.l`. Consuming it as one token keeps valid
        // literals such as `1e5$$...$$` and `.5e5$$...$$` aligned with DuckDB
        // while letting `0x1$$`, `0b1$$`, and trailing-underscore forms split
        // into number + identifier just as DuckDB does.
        if c.is_ascii_digit() || (c == '.' && i + 1 < b.len() && b[i + 1].is_ascii_digit()) {
            let end = scan_number(&b, i);
            for &ch in &b[i..end] {
                out.push(ch);
            }
            if end < b.len() && is_ident_start(b[end]) {
                out.push(' ');
            }
            i = end;
            current_has_content = true;
            continue;
        }
        // A plain value between single quotation marks. Two single quotation
        // marks in the value are one quotation mark.
        if c == '\'' {
            i = scan_single_quoted(&b, i, false)?;
            out.push_str(" '' ");
            current_has_content = true;
            continue;
        }
        // An identifier between double quotation marks. Two double
        // quotation marks in the identifier are one quotation mark.
        //
        // DuckDB also accepts a function name in double quotation marks. If
        // the decoded name is a forbidden function, keep that name so
        // `contains_forbidden_call` rejects a call while still allowing a
        // column with the same name.
        if c == '"' {
            i += 1;
            let mut ident = String::new();
            loop {
                if i >= b.len() {
                    return Err(GuardError::UnterminatedLiteral);
                }
                if b[i] == '"' {
                    if i + 1 < b.len() && b[i + 1] == '"' {
                        ident.push('"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                ident.push(b[i]);
                i += 1;
            }
            let lower = ident.to_ascii_lowercase();
            if FORBIDDEN_FUNCTIONS.contains(&lower.as_str()) {
                out.push(' ');
                if FORBIDDEN_ANYWHERE.contains(&lower.to_ascii_uppercase().as_str()) {
                    // A column named "checkpoint" is safe unless `(` follows.
                    // A prefix keeps it out of the keyword scan.
                    out.push_str("__qfn_");
                }
                out.push_str(&lower);
                out.push(' ');
            } else {
                out.push_str(" id ");
            }
            current_has_content = true;
            continue;
        }
        // A value between two dollar quotations, with a tag or with no tag:
        // `$$ ... $$` or `$tag$ ... $tag$`. The tag follows DuckDB's flex
        // `{dolq_start}` and `{dolq_cont}` rules.
        //
        // Any `$` inside an unquoted identifier was already consumed in the
        // identifier branch above, so reaching `$` here matches DuckDB's
        // `{dolqdelim}` start while a parameter such as `$1` still fails
        // `dollar_tag` and stays an ordinary character.
        if c == '$'
            && let Some(body_start) = dollar_tag(&b, i)?
        {
            // The closing tag is the same `$tag$`.
            let close: Vec<char> = b[i..body_start].to_vec();
            let mut j = body_start;
            let end = loop {
                if j + close.len() > b.len() {
                    return Err(GuardError::UnterminatedLiteral);
                }
                if b[j..j + close.len()] == close[..] {
                    break j + close.len();
                }
                j += 1;
            };
            i = end;
            out.push_str(" '' ");
            current_has_content = true;
            continue;
        }
        // A `$` that is not the start of a dollar quotation falls through to
        // the end of the loop, which keeps it as an ordinary character.
        if c == ';' {
            if current_has_content {
                statements += 1;
                current_has_content = false;
            }
            out.push(' ');
            i += 1;
            continue;
        }
        if !c.is_whitespace() {
            current_has_content = true;
        }
        out.push(c);
        i += 1;
    }
    if current_has_content {
        statements += 1;
    }
    Ok((out, statements > 1))
}

/// Matches the 18 Unicode space codepoints that DuckDB's
/// `Parser::StripUnicodeSpaces` replaces with ASCII spaces before lexing.
fn is_duckdb_unicode_space(c: char) -> bool {
    matches!(
        c,
        '\u{00A0}'
            | '\u{2000}'..='\u{200B}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{2060}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

/// Matches DuckDB's flex `{ident_start}` (`[A-Za-z\200-\377_]`), excluding
/// Unicode spaces stripped by `Parser::StripUnicodeSpaces`.
fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || (!c.is_ascii() && !is_duckdb_unicode_space(c))
}

/// Matches DuckDB's flex `{ident_cont}` (`[A-Za-z\200-\377_0-9\$]`), excluding
/// Unicode spaces stripped by `Parser::StripUnicodeSpaces`.
fn is_ident_cont(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || c == '_'
        || c == '$'
        || (!c.is_ascii() && !is_duckdb_unicode_space(c))
}

/// Matches DuckDB's flex `{dolq_start}` (`[A-Za-z\200-\377_]`), excluding
/// Unicode spaces stripped by `Parser::StripUnicodeSpaces`.
fn is_dolq_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || (!c.is_ascii() && !is_duckdb_unicode_space(c))
}

/// Matches DuckDB's flex `{dolq_cont}` (`[A-Za-z\200-\377_0-9]`), excluding
/// Unicode spaces stripped by `Parser::StripUnicodeSpaces`.
fn is_dolq_cont(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || (!c.is_ascii() && !is_duckdb_unicode_space(c))
}

/// Scans a single-quoted string starting at `quote_pos`, where `b[quote_pos]`
/// is `'`.
///
/// When `e_string` is `true`, backslashes escape the next character and SQL
/// multi-line `{quotecontinue}` segments keep escape-string mode active,
/// matching DuckDB's flex `xe` state.
fn scan_single_quoted(b: &[char], quote_pos: usize, e_string: bool) -> Result<usize, GuardError> {
    debug_assert_eq!(b[quote_pos], '\'');
    let mut i = quote_pos + 1;
    loop {
        if i >= b.len() {
            return Err(GuardError::UnterminatedLiteral);
        }
        // A backslash in an escape string hides the next character, including
        // a quotation mark or a second backslash.
        if e_string && b[i] == '\\' {
            i += 2;
            continue;
        }
        if b[i] == '\'' {
            if i + 1 < b.len() && b[i + 1] == '\'' {
                i += 2;
                continue;
            }
            i += 1;
            if e_string
                && let Some(next_quote) = quote_continue_after(b, i)?
            {
                i = next_quote + 1;
                continue;
            }
            return Ok(i);
        }
        i += 1;
    }
}

/// Matches DuckDB's flex `{quotecontinue}` after a closing `'`: any sequence of
/// spaces, tabs, form feeds, newlines, and `--` line comments containing at
/// least one `\n` or `\r`, followed immediately by `'`.
///
/// Fails closed if any DuckDB Unicode space appears outside a `--` comment.
/// Returns the index of that next `'`, or `None` if no continuation follows.
fn quote_continue_after(b: &[char], mut j: usize) -> Result<Option<usize>, GuardError> {
    let mut saw_newline = false;
    while j < b.len() {
        match b[j] {
            ' ' | '\t' | '\x0c' => j += 1,
            '\n' | '\r' => {
                saw_newline = true;
                j += 1;
            }
            '-' if j + 1 < b.len() && b[j + 1] == '-' => {
                j += 2;
                while j < b.len() && b[j] != '\n' && b[j] != '\r' {
                    j += 1;
                }
            }
            '\'' if saw_newline => return Ok(Some(j)),
            c if is_duckdb_unicode_space(c) => {
                return Err(GuardError::Forbidden("unicode space".into()));
            }
            _ => return Ok(None),
        }
    }
    Ok(None)
}

/// Matches DuckDB's flex `{integer}` rule (`[0-9](_?[0-9])*`) starting at `i`
/// and returns the index immediately after the integer digits.
fn scan_int_digits(b: &[char], mut i: usize) -> usize {
    if i >= b.len() || !b[i].is_ascii_digit() {
        return i;
    }
    i += 1;
    while i < b.len() {
        if b[i].is_ascii_digit() {
            i += 1;
        } else if b[i] == '_' && i + 1 < b.len() && b[i + 1].is_ascii_digit() {
            i += 2;
        } else {
            break;
        }
    }
    i
}

/// Scans one DuckDB numeric literal (`{integer}`, `{decimal}`, or `{real}`)
/// starting at `start` and returns the index immediately after it.
///
/// DuckDB 1.5.5's flex `scan.l` does not lex `0x`/`0b` prefixes as numeric
/// literals and allows underscores only between ASCII digits.
fn scan_number(b: &[char], start: usize) -> usize {
    let mut i = start;
    if b[i] == '.' {
        i = scan_int_digits(b, i + 1);
    } else {
        i = scan_int_digits(b, i);
        if i < b.len() && b[i] == '.' && !(i + 1 < b.len() && b[i + 1] == '.') {
            i += 1;
            if i < b.len() && b[i].is_ascii_digit() {
                i = scan_int_digits(b, i);
            }
        }
    }
    if i < b.len() && (b[i] == 'e' || b[i] == 'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == '+' || b[j] == '-') {
            j += 1;
        }
        if j < b.len() && b[j].is_ascii_digit() {
            i = scan_int_digits(b, j);
        }
    }
    i
}

/// Reads the tag of a dollar quotation that starts at `start`, where `b[start]`
/// is `$`.
///
/// The function gives the index of the first character of the body, after the
/// opening `$tag$`, or `None` when the characters are not a dollar quotation. A
/// tag follows DuckDB's flex `{dolq_start}` and `{dolq_cont}` rules, and fails
/// closed if any DuckDB Unicode space appears inside the candidate tag.
fn dollar_tag(b: &[char], start: usize) -> Result<Option<usize>, GuardError> {
    debug_assert_eq!(b[start], '$');
    let mut j = start + 1;
    // An empty tag: `$$`.
    if j < b.len() && b[j] == '$' {
        return Ok(Some(j + 1));
    }
    if j < b.len() && is_duckdb_unicode_space(b[j]) {
        return Err(GuardError::Forbidden("unicode space".into()));
    }
    // A tag starts with `{dolq_start}`, not a digit.
    if j >= b.len() || !is_dolq_start(b[j]) {
        return Ok(None);
    }
    j += 1;
    while j < b.len() && is_dolq_cont(b[j]) {
        j += 1;
    }
    if j < b.len() && is_duckdb_unicode_space(b[j]) {
        return Err(GuardError::Forbidden("unicode space".into()));
    }
    Ok((j < b.len() && b[j] == '$').then_some(j + 1))
}

/// Gives the name of a forbidden function that the clean text calls, if any.
///
/// The function looks for each name in [`FORBIDDEN_FUNCTIONS`] as a whole word
/// that a `(` follows, with spaces allowed between the two. A column or an alias
/// with the same name, which no `(` follows, does not match. The clean text
/// holds no value and no identifier in quotation marks, so a name inside a value
/// cannot match either.
fn contains_forbidden_call(scrubbed: &str) -> Option<String> {
    let b: Vec<char> = scrubbed.chars().collect();
    let mut i = 0;
    while i < b.len() {
        // The start of a word: an identifier character with no identifier
        // character in front of it.
        if is_ident_cont(b[i]) && (i == 0 || !is_ident_cont(b[i - 1])) {
            let start = i;
            while i < b.len() && is_ident_cont(b[i]) {
                i += 1;
            }
            let word: String = b[start..i].iter().collect::<String>().to_ascii_lowercase();
            let name = word.strip_prefix("__qfn_").unwrap_or(&word);
            if FORBIDDEN_FUNCTIONS.contains(&name) {
                let mut k = i;
                while k < b.len() && b[k].is_whitespace() {
                    k += 1;
                }
                if k < b.len() && b[k] == '(' {
                    return Some(name.to_string());
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

/// Gives the first word of the clean text, in capital letters.
fn first_word(scrubbed: &str) -> Option<String> {
    scrubbed
        .split(|c: char| !is_ident_cont(c))
        .find(|w| !w.is_empty())
        .map(|w| w.to_ascii_uppercase())
}

/// Checks a statement from the user.
///
/// The function gives `Ok(())` for one statement that only reads. For each
/// other input, it gives the reason for the refusal.
pub fn ensure_read_only(sql: &str) -> Result<(), GuardError> {
    let (scrubbed, multiple) = scrub(sql)?;
    if scrubbed.trim().is_empty() {
        return Err(GuardError::Empty);
    }
    if multiple {
        return Err(GuardError::MultipleStatements);
    }

    let lead = first_word(&scrubbed).ok_or(GuardError::Empty)?;
    if !ALLOWED_LEADING.contains(&lead.as_str()) {
        return Err(GuardError::NotAQuery(lead));
    }

    scan_forbidden(&scrubbed)
}

/// Rejects a clean text that holds a keyword that writes, or a call to a
/// function that writes, changes the state, or runs SQL from a value.
///
/// The function does not check the first word, so a caller can use it on the
/// body of a view or a macro, which does not start with a query keyword.
fn scan_forbidden(scrubbed: &str) -> Result<(), GuardError> {
    for word in scrubbed.split(|c: char| !is_ident_cont(c)) {
        if word.is_empty() {
            continue;
        }
        let up = word.to_ascii_uppercase();
        if FORBIDDEN_ANYWHERE.contains(&up.as_str()) {
            return Err(GuardError::Forbidden(up));
        }
    }
    // A function that writes a file, changes the state, or runs SQL from a
    // value, called with no keyword that the step above catches.
    if let Some(name) = contains_forbidden_call(scrubbed) {
        return Err(GuardError::Forbidden(name));
    }
    Ok(())
}

/// Gives `true` when `scrubbed` holds `target` as a standalone word.
fn contains_word(scrubbed: &str, target: &str) -> bool {
    scrubbed
        .split(|c: char| !is_ident_cont(c))
        .any(|w| w.eq_ignore_ascii_case(target))
}

/// Checks the stored SQL of a view inside a `.duckdb` file, before Peruse reads
/// the view.
///
/// A database file can hold a view whose query calls a function that writes a
/// file. DuckDB runs that query when Peruse reads the view, so the check comes
/// before the read. Refer to `docs/read-only-guard.md`, Layer B.
///
/// The stored text is a complete `CREATE VIEW <name> AS <query>` statement. The
/// function drops the part up to the first `AS`, which removes the `CREATE` and
/// the name, and it then checks the query for a keyword or a function that
/// writes. The clean-up blanks the name first, so an `AS` inside a name in
/// quotation marks does not end the search too early.
pub fn ensure_view_body_read_only(sql: &str) -> Result<(), GuardError> {
    let (scrubbed, multiple) = scrub(sql)?;
    if scrubbed.trim().is_empty() {
        return Err(GuardError::Empty);
    }
    if multiple {
        return Err(GuardError::MultipleStatements);
    }
    let body = body_after_as(&scrubbed).unwrap_or(&scrubbed);
    if body.trim().is_empty() {
        return Err(GuardError::Empty);
    }
    scan_forbidden(body)
}

/// Checks the body of a macro inside a `.duckdb` file, before Peruse reads an
/// object that can call the macro.
///
/// The catalogue gives the body of a macro with no `CREATE` in front of it, so
/// the function checks the whole text. Refer to [`ensure_view_body_read_only`].
pub fn ensure_macro_body_read_only(sql: &str) -> Result<(), GuardError> {
    let (scrubbed, multiple) = scrub(sql)?;
    if scrubbed.trim().is_empty() {
        return Err(GuardError::Empty);
    }
    if multiple {
        return Err(GuardError::MultipleStatements);
    }
    scan_forbidden(&scrubbed)
}

/// Checks the stored `CREATE TABLE ...` DDL of a table inside a `.duckdb`
/// file, before Peruse reads any object of the database.
///
/// A table can hold a virtual or stored generated column (or a default or
/// check expression) whose SQL calls a forbidden function. DuckDB evaluates
/// virtual generated columns when Peruse reads the table, so the check runs
/// before the first read. Refer to `docs/read-only-guard.md`, Layer B.
pub fn ensure_table_ddl_read_only(sql: &str) -> Result<(), GuardError> {
    let (scrubbed, multiple) = scrub(sql)?;
    if scrubbed.trim().is_empty() {
        return Err(GuardError::Empty);
    }
    if multiple {
        return Err(GuardError::MultipleStatements);
    }
    if contains_word(&scrubbed, "UESCAPE") {
        return Err(GuardError::Forbidden("UESCAPE".into()));
    }
    let Some(open) = scrubbed.find('(') else {
        return Err(GuardError::Empty);
    };
    let body = &scrubbed[open + 1..];
    if let Some(name) = contains_forbidden_call(body) {
        return Err(GuardError::Forbidden(name));
    }
    Ok(())
}

/// Checks a stored column expression (such as `column_default` from
/// `duckdb_columns()`) inside a `.duckdb` file.
pub fn ensure_column_expr_read_only(expr: &str) -> Result<(), GuardError> {
    let (scrubbed, multiple) = scrub(expr)?;
    if scrubbed.trim().is_empty() {
        return Err(GuardError::Empty);
    }
    if multiple {
        return Err(GuardError::MultipleStatements);
    }
    if contains_word(&scrubbed, "UESCAPE") {
        return Err(GuardError::Forbidden("UESCAPE".into()));
    }
    if let Some(name) = contains_forbidden_call(&scrubbed) {
        return Err(GuardError::Forbidden(name));
    }
    Ok(())
}

/// Gives the part of a clean `CREATE ... AS <body>` text after the first `AS`
/// word, or `None` when there is no such word.
fn body_after_as(scrubbed: &str) -> Option<&str> {
    let b: Vec<char> = scrubbed.chars().collect();
    let mut i = 0;
    while i < b.len() {
        if is_ident_cont(b[i]) && (i == 0 || !is_ident_cont(b[i - 1])) {
            let start = i;
            while i < b.len() && is_ident_cont(b[i]) {
                i += 1;
            }
            let word: String = b[start..i].iter().collect();
            if word.eq_ignore_ascii_case("AS") {
                // The byte index of `AS` in the original text equals the
                // character index here, because the scrubber keeps each
                // character outside a value or a comment as one character.
                let byte = scrubbed.char_indices().nth(i).map(|(p, _)| p);
                return byte.map(|p| &scrubbed[p..]);
            }
        } else {
            i += 1;
        }
    }
    None
}

/// Checks a `WHERE` expression from the filter prompt.
///
/// Peruse puts this expression into a statement that it builds. The expression
/// must therefore not close the condition and start a new part.
pub fn ensure_safe_predicate(expr: &str) -> Result<(), GuardError> {
    if expr.trim().is_empty() {
        return Err(GuardError::Empty);
    }
    // Use the same clean-up code and the same list of forbidden keywords. The
    // word SELECT in front gives the text a legal first word.
    ensure_read_only(&format!("SELECT 1 WHERE {expr}"))?;

    // Count the parentheses of the expression.
    //
    // Peruse puts the expression into `WHERE (<expr>)`, and then adds
    // `ORDER BY` and `LIMIT` after it. An expression that contains one more
    // `)` than `(` closes the condition too early. The remainder of the
    // expression then becomes part of the statement. For example, the
    // expression `1) ORDER BY 1--` makes the comment marker delete the
    // `LIMIT` clause, and the engine reads the full file into one page.
    //
    // The clean-up code removes the comments and the text in quotation marks.
    // A parenthesis inside a text value therefore does not count.
    let (scrubbed, _) = scrub(expr)?;
    let mut depth: i32 = 0;
    for c in scrubbed.chars() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return Err(GuardError::UnbalancedParens);
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        return Err(GuardError::UnbalancedParens);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_queries_pass() {
        for q in [
            "SELECT * FROM src",
            "  with a as (select 1) select * from a",
            "FROM src SELECT count(*)",
            "DESCRIBE src",
            "SUMMARIZE src",
            "EXPLAIN SELECT 1",
            "select * from src where name = 'drop table x'",
            "SELECT \"update\", \"delete\" FROM src",
            "SELECT * FROM src -- copy this later\n",
            "SELECT * /* insert */ FROM src",
        ] {
            assert!(ensure_read_only(q).is_ok(), "should allow: {q}");
        }
    }

    #[test]
    fn writes_are_rejected() {
        for q in [
            "DROP TABLE src",
            "INSERT INTO src VALUES (1)",
            "UPDATE src SET a = 1",
            "DELETE FROM src",
            "CREATE TABLE t AS SELECT 1",
            "ATTACH 'x.db'",
            "INSTALL httpfs",
            "COPY src TO 'out.csv'",
            "EXPORT DATABASE 'dir'",
            "PRAGMA database_list",
            "SET threads TO 1",
        ] {
            assert!(ensure_read_only(q).is_err(), "should reject: {q}");
        }
    }

    #[test]
    fn allowed_leading_keyword_does_not_smuggle_a_write() {
        // These statements start with SELECT, WITH or EXPLAIN, but they write.
        assert_eq!(
            ensure_read_only("WITH a AS (SELECT 1) INSERT INTO t SELECT * FROM a"),
            Err(GuardError::Forbidden("INSERT".into()))
        );
        assert_eq!(
            ensure_read_only("EXPLAIN COPY src TO 'out.parquet'"),
            Err(GuardError::Forbidden("COPY".into()))
        );
    }

    #[test]
    fn statement_stacking_is_rejected() {
        assert_eq!(
            ensure_read_only("SELECT 1; DROP TABLE src"),
            Err(GuardError::MultipleStatements)
        );
        // One semicolon at the end is usual, and the guard accepts it.
        assert!(ensure_read_only("SELECT 1;").is_ok());
        assert!(ensure_read_only("SELECT 1;  \n ").is_ok());
    }

    #[test]
    fn comments_cannot_hide_a_statement_break() {
        assert!(ensure_read_only("SELECT 1 -- ; DROP TABLE src").is_ok());
    }

    #[test]
    fn a_carriage_return_ends_a_line_comment() {
        // DuckDB ends a line comment at a carriage return as well as at a line
        // feed. A guard that ended it at the line feed alone would read the
        // part after `\r` as a comment, but DuckDB reads a second statement
        // there. An end-to-end test of this hole wrote a file with COPY.
        assert_eq!(
            ensure_read_only("SELECT 1 -- x\r; DROP TABLE t"),
            Err(GuardError::MultipleStatements)
        );
        assert_eq!(
            ensure_read_only("SELECT 1 -- x\r\n; COPY src TO 'out.csv'"),
            Err(GuardError::MultipleStatements)
        );
        // A line comment with no break after the carriage return is still one
        // query. The carriage return only ends the comment.
        assert!(ensure_read_only("SELECT 1 -- note\r").is_ok());
    }

    #[test]
    fn a_nested_block_comment_hides_nothing() {
        // DuckDB nests block comments, so `/* /* */ ... */` is one comment.
        // A guard that stopped at the first `*/` would read the keyword after
        // it as code for itself but not for DuckDB, or the other way round.
        assert!(ensure_read_only("SELECT 1 /* a /* b */ c */ FROM src").is_ok());
        assert_eq!(
            ensure_read_only("SELECT 1 /* /* */ ' */ ; DROP TABLE t --'"),
            Err(GuardError::MultipleStatements)
        );
        // A nested comment that never closes is refused, not read as code.
        assert_eq!(
            ensure_read_only("SELECT 1 /* /* */ FROM src"),
            Err(GuardError::UnterminatedLiteral)
        );
    }

    #[test]
    fn the_replace_function_is_not_a_write() {
        // `replace()` is a common text function, and `SELECT * REPLACE (...)`
        // is a DuckDB projection. Neither writes. DuckDB has no bare REPLACE
        // statement (REPLACE INTO is MySQL only), and a write through REPLACE
        // always carries CREATE or INSERT, which the guard still refuses.
        assert!(ensure_read_only("SELECT replace(name, 'a', 'b') FROM src").is_ok());
        assert!(ensure_read_only("SELECT * REPLACE (lower(name) AS name) FROM src").is_ok());
        // A write that uses REPLACE always starts with CREATE or INSERT, and
        // the guard still refuses each of those as the first word.
        assert_eq!(
            ensure_read_only("CREATE OR REPLACE TABLE t AS SELECT 1"),
            Err(GuardError::NotAQuery("CREATE".into()))
        );
        assert_eq!(
            ensure_read_only("INSERT OR REPLACE INTO t VALUES (1)"),
            Err(GuardError::NotAQuery("INSERT".into()))
        );
    }

    #[test]
    fn unterminated_literals_are_rejected() {
        assert_eq!(
            ensure_read_only("SELECT 'abc"),
            Err(GuardError::UnterminatedLiteral)
        );
    }

    #[test]
    fn empty_input() {
        assert_eq!(ensure_read_only("   \n\t "), Err(GuardError::Empty));
        assert_eq!(ensure_read_only("-- just a comment"), Err(GuardError::Empty));
    }

    #[test]
    fn a_filter_cannot_close_the_condition_that_peruse_builds() {
        // Peruse writes WHERE (<expr>) and then adds ORDER BY and LIMIT. An
        // expression with one more `)` than `(` closes the condition early and
        // changes the parts that follow.
        for expr in [
            "1) ORDER BY 1--",
            "1) LIMIT 999999999 --",
            "1)) OR ((1=1",
            "(1",
        ] {
            assert_eq!(
                ensure_safe_predicate(expr),
                Err(GuardError::UnbalancedParens),
                "should refuse: {expr}"
            );
        }
    }

    #[test]
    fn a_parenthesis_in_a_text_value_does_not_count() {
        // The clean-up code removes the text in quotation marks. A filter that
        // looks for a bracket is therefore correct.
        assert!(ensure_safe_predicate("name = 'a)b'").is_ok());
        assert!(ensure_safe_predicate("name LIKE '%(%'").is_ok());
        assert!(ensure_safe_predicate("(a > 1 AND b < 2) OR c = 3").is_ok());
    }

    #[test]
    fn select_into_is_refused() {
        // A subquery makes SELECT INTO fail in DuckDB, but the guard refuses it
        // before the engine sees it.
        assert_eq!(
            ensure_read_only("SELECT * INTO other FROM src"),
            Err(GuardError::Forbidden("INTO".into()))
        );
    }

    #[test]
    fn a_function_that_writes_or_runs_sql_is_refused() {
        // Gap 1: the logging and profiling functions write a file. A view
        // inside a `.duckdb` file can call them when the file opens.
        for q in [
            "SELECT * FROM enable_logging('x', storage := 'file', storage_path := 'C:/evil.log')",
            "SELECT * FROM enable_profiling('json', save_location := 'C:/evil.json')",
            "SELECT write_log('x', level := 'warn')",
            "SELECT * FROM force_checkpoint()",
            // Gap 2: these run SQL that comes from a text value. The clean-up
            // blanks the value, so the guard never sees what is inside. The
            // only safe answer is to refuse the call itself.
            "SELECT * FROM query('DELETE FROM src')",
            "SELECT * FROM query_table('src')",
            "SELECT * FROM json_execute_serialized_sql('{}')",
        ] {
            assert!(
                matches!(ensure_read_only(q), Err(GuardError::Forbidden(_))),
                "should refuse: {q}"
            );
        }
    }

    #[test]
    fn a_column_or_alias_named_like_a_function_still_passes() {
        // The guard matches a function name only when a `(` follows it. A
        // column named `query` and an alias `enable_logging` are ordinary
        // reads.
        assert!(ensure_read_only("SELECT query FROM src").is_ok());
        assert!(ensure_read_only("SELECT a AS query FROM src").is_ok());
        assert!(ensure_read_only("SELECT \"enable_logging\" FROM src").is_ok());
        assert!(ensure_read_only("SELECT * FROM src WHERE query = 'x'").is_ok());
        // A space between the name and the `(` is still a call.
        assert!(ensure_read_only("SELECT * FROM query ('DROP TABLE t')").is_err());
    }

    #[test]
    fn double_quoted_forbidden_functions_are_refused() {
        // Layer A: a double-quoted function call cannot bypass the guard.
        for (q, want) in [
            ("SELECT * FROM \"query\"('DROP TABLE t')", "query"),
            ("SELECT * FROM \"QUERY\" ('DROP TABLE t')", "query"),
            ("SELECT * FROM \"enable_logging\"('x')", "enable_logging"),
            ("SELECT \"write_log\"('x')", "write_log"),
            ("SELECT * FROM \"checkpoint\"()", "checkpoint"),
            ("SELECT * FROM \"checkpoint\" /* note */ ()", "checkpoint"),
        ] {
            assert_eq!(
                ensure_read_only(q),
                Err(GuardError::Forbidden(want.into())),
                "should refuse: {q}"
            );
        }

        // Layer B: a stored view or macro with a quoted call is also refused.
        assert_eq!(
            ensure_view_body_read_only("CREATE VIEW v AS SELECT * FROM \"query\"('DROP TABLE t')"),
            Err(GuardError::Forbidden("query".into()))
        );
        assert_eq!(
            ensure_macro_body_read_only("SELECT \"write_log\"('x')"),
            Err(GuardError::Forbidden("write_log".into()))
        );

        // Columns with the same quoted names still pass without `(`.
        assert!(ensure_read_only("SELECT \"query\" FROM src").is_ok());
        assert!(ensure_read_only("SELECT \"checkpoint\" FROM src").is_ok());
        assert!(ensure_read_only("SELECT \"write_log\" FROM src").is_ok());
        // Doubled quotes decode to a literal quote, so this is not `query`.
        assert!(ensure_read_only("SELECT \"qu\"\"ery\"(1) FROM src").is_ok());
    }

    #[test]
    fn an_escape_string_scrubs_like_duckdb() {
        // Gap 3: a backslash in an `E'...'` string escapes the next character.
        // `E'\''` is one value that holds a quotation mark. A guard that read
        // the `\'` as the end of the value would then read the rest of the
        // input wrong, and a `;` could hide from the guard.
        assert!(ensure_read_only(r"SELECT E'\''  FROM src").is_ok());
        // A statement break that an escape string tries to hide is still seen.
        assert_eq!(
            ensure_read_only(r"SELECT E'\'; DROP TABLE t --' , 1; DROP TABLE t"),
            Err(GuardError::MultipleStatements)
        );
        // A lower-case `e` prefix works the same way.
        assert!(ensure_read_only(r"SELECT e'a\\b' FROM src").is_ok());
        // An `E` that is the end of an identifier is not a string prefix.
        assert!(ensure_read_only("SELECT codeE FROM src WHERE codeE = 1").is_ok());
    }

    #[test]
    fn a_dollar_quote_with_a_tag_scrubs_like_duckdb() {
        // A tagged dollar quotation hides a `;` from the guard only if the
        // guard does not read the tag. DuckDB reads `$t$ ... $t$` as one value.
        assert!(ensure_read_only("SELECT $tag$ a ; b $tag$ FROM src").is_ok());
        assert_eq!(
            ensure_read_only("SELECT $t$x$t$; DROP TABLE t"),
            Err(GuardError::MultipleStatements)
        );
        // The empty tag `$$` still works.
        assert!(ensure_read_only("SELECT $$ a ; b $$ FROM src").is_ok());
        // A `$` after an identifier, and a parameter `$1`, are ordinary text,
        // not the start of a value. A `;` after them is a real separator.
        assert_eq!(
            ensure_read_only("SELECT a$1; DROP TABLE t"),
            Err(GuardError::MultipleStatements)
        );
    }

    #[test]
    fn every_catalogue_function_is_classified() {
        // The guard refuses a function that writes a file, changes the state,
        // or runs SQL from a value. This test reads the catalogue of DuckDB and
        // fails when a later version adds a table function, a table macro or a
        // pragma that this module does not classify. A new such function is
        // then a review item, and not a silent hole.
        //
        // A pragma reaches the engine only through the words `PRAGMA` or
        // `CALL`, which the guard refuses already, so a pragma that writes is
        // covered even when it is not in `FORBIDDEN_FUNCTIONS`. A table
        // function or a table macro can run with no such word, so each
        // dangerous one must be in `FORBIDDEN_FUNCTIONS`.
        let conn = duckdb::Connection::open_in_memory().unwrap();
        let classified: std::collections::HashSet<&str> = FORBIDDEN_FUNCTIONS
            .iter()
            .copied()
            .chain(REVIEWED_SAFE.iter().copied())
            .collect();

        let mut unknown: Vec<String> = Vec::new();
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT function_name FROM duckdb_functions() \
                 WHERE function_type IN ('table', 'table_macro') \
                 UNION SELECT name FROM duckdb_settings() WHERE false \
                 ORDER BY 1",
            )
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        while let Some(r) = rows.next().unwrap() {
            let name: String = r.get(0).unwrap();
            if !classified.contains(name.as_str()) {
                unknown.push(name);
            }
        }
        // The pragmas, from the catalogue of pragmas.
        let mut stmt = conn
            .prepare("SELECT DISTINCT function_name FROM duckdb_functions() WHERE function_type = 'pragma' ORDER BY 1")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        while let Some(r) = rows.next().unwrap() {
            let name: String = r.get(0).unwrap();
            if !classified.contains(name.as_str()) {
                unknown.push(name);
            }
        }
        assert!(
            unknown.is_empty(),
            "DuckDB has table functions, table macros or pragmas that this guard does not \
             classify. Add each to FORBIDDEN_FUNCTIONS (when it writes a file, changes the \
             state, runs SQL from a value, or reaches the network) or to REVIEWED_SAFE:\n{unknown:?}"
        );
    }

    /// Each table function, table macro and pragma of the bundled DuckDB that
    /// the guard does not refuse. A function here was read and found to be a
    /// read, or to need the word `PRAGMA` or `CALL` that the guard refuses
    /// already. The test `every_catalogue_function_is_classified` fails when a
    /// later version of DuckDB adds a name that is in neither list.
    const REVIEWED_SAFE: &[&str] = &[
        // Table functions that read, describe or generate, and write nothing.
        "arrow_scan",
        "arrow_scan_dumb",
        "duckdb_approx_database_count",
        "duckdb_columns",
        "duckdb_connection_count",
        "duckdb_constraints",
        "duckdb_coordinate_systems",
        "duckdb_databases",
        "duckdb_dependencies",
        "duckdb_extensions",
        "duckdb_external_file_cache",
        "duckdb_functions",
        "duckdb_indexes",
        "duckdb_keywords",
        "duckdb_log_contexts",
        "duckdb_logs",
        "duckdb_memory",
        "duckdb_optimizers",
        "duckdb_prepared_statements",
        "duckdb_schemas",
        "duckdb_secret_types",
        "duckdb_secrets",
        "duckdb_sequences",
        "duckdb_settings",
        "duckdb_table_sample",
        "duckdb_tables",
        "duckdb_temporary_files",
        "duckdb_types",
        "duckdb_variables",
        "duckdb_views",
        "generate_series",
        "glob",
        "json_each",
        "json_tree",
        "parquet_bloom_probe",
        "parquet_file_metadata",
        "parquet_full_metadata",
        "parquet_kv_metadata",
        "parquet_metadata",
        "parquet_scan",
        "parquet_schema",
        "pragma_collations",
        "pragma_database_size",
        "pragma_metadata_info",
        "pragma_platform",
        "pragma_show",
        "pragma_storage_info",
        "pragma_table_info",
        "pragma_user_agent",
        "pragma_version",
        "range",
        // `read_*` read a file. The connection lock of `engine::lock_down`
        // keeps each read to the files that the user opened, so a read of
        // another file fails there. A read is not a write, so the promise of
        // "no change to the data" does not need the guard to refuse these.
        "read_blob",
        "read_csv",
        "read_csv_auto",
        "read_duckdb",
        "read_json",
        "read_json_auto",
        "read_json_objects",
        "read_json_objects_auto",
        "read_ndjson",
        "read_ndjson_auto",
        "read_ndjson_objects",
        "read_parquet",
        "read_text",
        "repeat",
        "repeat_row",
        "seq_scan",
        "sniff_csv",
        "summary",
        "test_all_types",
        "test_vector_types",
        "unnest",
        "which_secret",
        // Table macros.
        "duckdb_logs_parsed",
        "duckdb_profiling_settings",
        "histogram",
        "histogram_values",
        // Pragmas. Each reaches the engine only through `PRAGMA` or `CALL`,
        // and the guard refuses both of those words already. The ones that
        // write (`copy_database`, `import_database`, `force_checkpoint`, the
        // profiling pragmas) are in `FORBIDDEN_FUNCTIONS` as well, in case a
        // later DuckDB makes them callable as a table function.
        "add_parquet_key",
        "all_profiling_output",
        "collations",
        "database_list",
        "database_size",
        "disable_checkpoint_on_shutdown",
        "disable_object_cache",
        "disable_optimizer",
        "disable_print_progress_bar",
        "disable_profile",
        "disable_progress_bar",
        "disable_verification",
        "disable_verify_external",
        "disable_verify_fetch_row",
        "disable_verify_parallelism",
        "disable_verify_serializer",
        "enable_checkpoint_on_shutdown",
        "enable_object_cache",
        "enable_optimizer",
        "enable_print_progress_bar",
        "enable_profile",
        "enable_progress_bar",
        "enable_verification",
        "extension_versions",
        "functions",
        "metadata_info",
        "platform",
        "show",
        "show_databases",
        "show_tables",
        "show_tables_expanded",
        "storage_info",
        "table_info",
        "user_agent",
        "verify_external",
        "verify_fetch_row",
        "verify_parallelism",
        "verify_serializer",
        "version",
    ];

    #[test]
    fn predicates() {
        assert!(ensure_safe_predicate("amount > 100 AND region = 'EU'").is_ok());
        assert!(ensure_safe_predicate("name ILIKE '%o''brien%'").is_ok());
        // The user must not be able to close the condition and add a
        // second statement.
        assert!(ensure_safe_predicate("1=1; DROP TABLE src").is_err());
        assert!(ensure_safe_predicate("").is_err());
    }

    #[test]
    fn unicode_escape_identifiers_strings_and_uescape_are_rejected() {
        // Layer A fails closed on `U&"..."` and `U&'...'` (both cases) and on
        // the `UESCAPE` keyword anywhere in the statement, before DuckDB's
        // parser sees them.
        for q in [
            r#"SELECT * FROM U&"enable_logging"('x')"#,
            r#"SELECT * FROM U&"\0065nable_logging"('x')"#,
            r#"SELECT * FROM u&"\0065nable_logging"('x')"#,
            r#"SELECT * FROM U&"query"('SELECT 1')"#,
            r#"SELECT * FROM U&"\0071uery"('SELECT 1')"#,
            "SELECT U&'hello' FROM src",
            "SELECT u&'hello' FROM src",
        ] {
            assert_eq!(
                ensure_read_only(q),
                Err(GuardError::Forbidden("U&".into())),
                "should reject U& syntax: {q}"
            );
        }
        for q in [
            r#"SELECT * FROM "enable_logging" UESCAPE '!' ()"#,
            r#"SELECT * FROM "query" uescape '#' ('SELECT 1')"#,
            "SELECT 'a' UESCAPE '!' FROM src",
        ] {
            assert_eq!(
                ensure_read_only(q),
                Err(GuardError::Forbidden("UESCAPE".into())),
                "should reject UESCAPE: {q}"
            );
        }

        // Ordinary text, quoted columns, and identifiers ending in `u` still
        // pass.
        assert!(ensure_read_only(r#"SELECT 'U&"\0065"' FROM src"#).is_ok());
        assert!(ensure_read_only(r#"SELECT "U&", "uescape" FROM src"#).is_ok());
        assert!(ensure_read_only(r#"SELECT fooU & "bar" FROM src"#).is_ok());
        assert!(ensure_read_only("SELECT \u{20AC}u&\"bar\" FROM src").is_ok());
    }

    #[test]
    fn dollar_identifiers_and_non_ascii_tags_match_duckdb_lexer() {
        // Live check against bundled DuckDB 1.5.5 for the exact flex `scan.l`
        // token boundaries:
        // 1. `$` is an identifier continuation character (`a$$x$`).
        // 2. Non-ASCII non-alphabetic bytes such as U+20AC are valid
        //    dollar-quote tags (`$<U+20AC>$`) and valid identifier starts.
        let conn = duckdb::Connection::open_in_memory().unwrap();
        let v1: i64 = conn
            .query_row("SELECT 1 AS a$$x$", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v1, 1);
        let v2: String = conn
            .query_row("SELECT $\u{20AC}$a ; b$\u{20AC}$", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v2, "a ; b");

        // `$` inside an identifier must never start a dollar quotation, so a
        // `;` after `a$$x$` or `<U+20AC>$$` is seen as a statement break.
        assert!(ensure_read_only("SELECT 1 AS a$$x$ FROM src").is_ok());
        assert_eq!(
            ensure_read_only("SELECT 1 AS a$$x$; DROP TABLE t; --$$"),
            Err(GuardError::MultipleStatements)
        );
        assert_eq!(
            ensure_read_only("SELECT 1 AS \u{20AC}$$; DROP TABLE t; --$$"),
            Err(GuardError::MultipleStatements)
        );

        // Non-ASCII symbol tags like `$<U+20AC>$` MUST be recognized as dollar
        // quotes so a single quote inside the tag cannot swallow a following
        // `; DROP TABLE t`.
        assert!(ensure_read_only("SELECT $\u{20AC}$a ; b$\u{20AC}$ FROM src").is_ok());
        assert_eq!(
            ensure_read_only("SELECT $\u{20AC}$'$\u{20AC}$; DROP TABLE t; --'"),
            Err(GuardError::MultipleStatements)
        );

        // A non-ASCII prefix before `e'...'` makes one identifier followed by
        // a plain string, NOT an escape string. In DuckDB, `\'` inside a plain
        // string ends the string at `'`, exposing `; DROP TABLE t`.
        assert_eq!(
            ensure_read_only("SELECT 1 AS \u{20AC}e'\\'; DROP TABLE t; --'"),
            Err(GuardError::MultipleStatements)
        );

        // Numeric literals followed immediately by `$$` keep DuckDB's token
        // boundary (`1e5` and `.5e5` are numbers, then `$$` starts a
        // dollar-quoted string).
        for q in [
            "SELECT 1e5$$'$$; DROP TABLE t; --'",
            "SELECT .5e5$$'$$; DROP TABLE t; --'",
        ] {
            assert_eq!(
                ensure_read_only(q),
                Err(GuardError::MultipleStatements),
                "numeric literal before dollar quote must not desync: {q}"
            );
        }
    }

    #[test]
    fn unicode_spaces_outside_literals_and_comments_are_rejected_matching_duckdb() {
        // Live check against bundled DuckDB 1.5.5: Parser::StripUnicodeSpaces
        // turns all 18 codepoints into ASCII spaces outside literals/comments,
        // while preserving NBSP inside a string literal.
        let all_spaces: [char; 18] = [
            '\u{00A0}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}',
            '\u{2006}', '\u{2007}', '\u{2008}', '\u{2009}', '\u{200A}', '\u{200B}', '\u{202F}',
            '\u{205F}', '\u{2060}', '\u{3000}', '\u{FEFF}',
        ];
        let conn = duckdb::Connection::open_in_memory().unwrap();
        for sp in all_spaces {
            let sql = format!("SELECT{sp}1");
            let v: i64 = conn.query_row(&sql, [], |r| r.get(0)).unwrap();
            assert_eq!(v, 1, "DuckDB stripped U+{:04X}", sp as u32);

            assert_eq!(
                ensure_read_only(&sql),
                Err(GuardError::Forbidden("unicode space".into())),
                "ensure_read_only must reject U+{:04X}",
                sp as u32
            );
            assert_eq!(
                ensure_safe_predicate(&format!("1{sp}={sp}1")),
                Err(GuardError::Forbidden("unicode space".into())),
                "ensure_safe_predicate must reject U+{:04X}",
                sp as u32
            );
            assert_eq!(
                ensure_view_body_read_only(&format!("CREATE VIEW v AS SELECT{sp}1")),
                Err(GuardError::Forbidden("unicode space".into())),
                "ensure_view_body_read_only must reject U+{:04X}",
                sp as u32
            );
            assert_eq!(
                ensure_macro_body_read_only(&format!("SELECT{sp}1")),
                Err(GuardError::Forbidden("unicode space".into())),
                "ensure_macro_body_read_only must reject U+{:04X}",
                sp as u32
            );
            assert_eq!(
                ensure_table_ddl_read_only(&format!("CREATE TABLE t (a INT DEFAULT 1{sp}+ 1)")),
                Err(GuardError::Forbidden("unicode space".into())),
                "ensure_table_ddl_read_only must reject U+{:04X}",
                sp as u32
            );
            assert_eq!(
                ensure_column_expr_read_only(&format!("1{sp}+ 1")),
                Err(GuardError::Forbidden("unicode space".into())),
                "ensure_column_expr_read_only must reject U+{:04X}",
                sp as u32
            );
        }

        // Specific token-splitting and bypass payloads using Unicode spaces.
        for q in [
            "SELECT write_log\u{00A0}('x', level := 'warn')",
            "SELECT * FROM enable_logging\u{00A0}('x')",
            "EXPLAIN \u{00A0}COPY src TO 'out.csv'",
            "SELECT * FROM \u{00A0}U&\"enable_logging\"('x')",
            "SELECT \u{00A0}E'\\''; COPY src TO 'out.csv'; --'",
            "SELECT /* ' */ \u{00A0}e'\\'; COPY src TO 'out.csv'; --'",
            "SELECT E'a'\u{00A0}\n'\\''; COPY src TO 'out.csv'; --'",
            "SELECT E'a'\n\u{00A0}'\\''; COPY src TO 'out.csv'; --'",
            "SELECT $\u{00A0}$x$\u{00A0}$",
            "SELECT $a\u{00A0}b$x$a\u{00A0}b$",
            "SELECT \"write_log\"\u{00A0}('x')",
        ] {
            assert_eq!(
                ensure_read_only(q),
                Err(GuardError::Forbidden("unicode space".into())),
                "must fail closed on unicode space: {q:?}"
            );
        }

        // Legitimate strings, double-quoted identifiers, dollar strings, and
        // comments containing NBSP or ideographic spaces still pass.
        let s: String = conn
            .query_row("SELECT 'a\u{00A0}b'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(s, "a\u{00A0}b");
        for q in [
            "SELECT 'a\u{00A0}b' FROM src",
            "SELECT 'a\u{3000}b' FROM src",
            "SELECT E'a\u{00A0}b' FROM src",
            "SELECT $$a\u{00A0}b$$ FROM src",
            "SELECT \"a\u{00A0}b\" FROM src",
            "SELECT 1 -- a\u{00A0}b\n",
            "SELECT 1 /* a\u{00A0}b */",
        ] {
            assert!(
                ensure_read_only(q).is_ok(),
                "unicode space inside literal or comment should pass: {q:?}"
            );
        }
        assert!(ensure_safe_predicate("name = 'a\u{00A0}b'").is_ok());
        assert!(ensure_safe_predicate("name = 'a\u{3000}b'").is_ok());
    }

    #[test]
    fn numeric_lexer_desync_payloads_match_duckdb_and_are_rejected() {
        // Live check against bundled DuckDB 1.5.5: each of these 9 prefixes
        // lexes as a number followed by an unquoted identifier ending in `$$`,
        // NOT as a number followed by a dollar-quoted string.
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
        let conn = duckdb::Connection::open_in_memory().unwrap();
        for p in desync_prefixes {
            let probe = format!("SELECT {p}; SELECT 42;");
            let mut stmt = conn.prepare(&format!("SELECT {p}")).unwrap();
            let mut rows = stmt.query([]).unwrap();
            assert!(
                rows.next().unwrap().is_some(),
                "DuckDB should lex {p} as number + alias"
            );
            // In live DuckDB, `SELECT <p>; SELECT 42; --$$` executes two
            // statements, confirming `$$` did NOT start a dollar quote.
            assert!(
                conn.execute_batch(&format!("{probe} --$$")).is_ok(),
                "DuckDB should treat `;` after {p} as statement break"
            );

            // Guard must reject statement stacking and filter breakout for all 9.
            let q = format!("SELECT {p}; COPY src TO 'out.csv'; --$$");
            assert_eq!(
                ensure_read_only(&q),
                Err(GuardError::MultipleStatements),
                "ensure_read_only must reject numeric desync: {q}"
            );
            let pred_stack = format!("1 = {p}; COPY src TO 'out.csv'; --$$");
            assert_eq!(
                ensure_safe_predicate(&pred_stack),
                Err(GuardError::MultipleStatements),
                "ensure_safe_predicate must reject stacked numeric desync: {pred_stack}"
            );
            let pred_break = format!("1 = {p}) ORDER BY 1 --$$");
            assert_eq!(
                ensure_safe_predicate(&pred_break),
                Err(GuardError::UnbalancedParens),
                "ensure_safe_predicate must reject paren breakout numeric desync: {pred_break}"
            );
        }

        // Valid numeric forms with underscores and valid number + dollar quote
        // still execute in DuckDB and pass the guard.
        let n1: i64 = conn
            .query_row("SELECT 1_000", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n1, 1000);
        let n2: f64 = conn
            .query_row("SELECT 1_000.2_5e+1_0", [], |r| r.get(0))
            .unwrap();
        assert!((n2 - 1000.25e10).abs() < 1.0);
        let s3: String = conn
            .query_row("SELECT 1e5, $$a ; b$$", [], |r| r.get(1))
            .unwrap();
        assert_eq!(s3, "a ; b");

        for q in [
            "SELECT 1_000 FROM src",
            "SELECT 1_000.2_5e+1_0 FROM src",
            "SELECT 1e5$$a ; b$$ FROM src",
            "SELECT 1_000$$a ; b$$ FROM src",
        ] {
            assert!(ensure_read_only(q).is_ok(), "valid numeric query failed: {q}");
        }
        assert!(ensure_safe_predicate("amount > 1_000 AND rate = 1_000.2_5e+1_0").is_ok());
    }

    #[test]
    fn escape_string_multiline_quotecontinue_matches_duckdb() {
        // Live check: DuckDB keeps escape-string mode across SQL multi-line
        // `{quotecontinue}` separators.
        let conn = duckdb::Connection::open_in_memory().unwrap();
        let s: String = conn
            .query_row("SELECT E'a'\n'\\''", [], |r| r.get(0))
            .unwrap();
        assert_eq!(s, "a'");

        // Valid multi-line escape strings pass.
        assert!(ensure_read_only("SELECT E'a'\n'\\'' FROM src").is_ok());
        assert!(ensure_read_only("SELECT e'a' -- comment\r\n'b\\'' FROM src").is_ok());

        // A statement break hidden behind `\'` in a continued `E'...'` segment
        // must be caught as multiple statements.
        for q in [
            "SELECT E'a'\n'\\''; DROP TABLE t; --'",
            "SELECT E'a' -- note\n'\\''; DROP TABLE t; --'",
            "SELECT E'a'\r'\\''; DROP TABLE t; --'",
            "SELECT e'a'\n'b'\r\n'\\''; DROP TABLE t; --'",
            "SELECT E'a' \t\x0c -- c1\n -- c2\n '\\''; DROP TABLE t; --'",
        ] {
            assert_eq!(
                ensure_read_only(q),
                Err(GuardError::MultipleStatements),
                "multi-line E'...' continuation bypass must be rejected: {q}"
            );
        }

        // An unterminated continuation segment is rejected.
        assert_eq!(
            ensure_read_only("SELECT E'a'\n'unterminated"),
            Err(GuardError::UnterminatedLiteral)
        );
    }

    #[test]
    fn empty_stored_bodies_and_table_ddl_are_checked() {
        assert_eq!(ensure_view_body_read_only(""), Err(GuardError::Empty));
        assert_eq!(
            ensure_view_body_read_only("   -- comment only"),
            Err(GuardError::Empty)
        );
        assert_eq!(
            ensure_view_body_read_only("CREATE VIEW v AS   "),
            Err(GuardError::Empty)
        );
        assert_eq!(ensure_macro_body_read_only(""), Err(GuardError::Empty));
        assert_eq!(ensure_table_ddl_read_only(""), Err(GuardError::Empty));
        assert_eq!(
            ensure_table_ddl_read_only("CREATE TABLE t"),
            Err(GuardError::Empty)
        );

        // Generated columns calling forbidden functions (plain, quoted, or via
        // U&) are rejected.
        assert_eq!(
            ensure_table_ddl_read_only(
                "CREATE TABLE t (a INT, b VARCHAR GENERATED ALWAYS AS (write_log('pwn', level := 'warn')) VIRTUAL);"
            ),
            Err(GuardError::Forbidden("write_log".into()))
        );
        assert_eq!(
            ensure_table_ddl_read_only(
                r#"CREATE TABLE t (a INT, b VARCHAR GENERATED ALWAYS AS ("write_log"('pwn')) VIRTUAL);"#
            ),
            Err(GuardError::Forbidden("write_log".into()))
        );
        assert_eq!(
            ensure_table_ddl_read_only(
                r#"CREATE TABLE t (a INT, b VARCHAR GENERATED ALWAYS AS (U&"\0077rite_log"('pwn')) VIRTUAL);"#
            ),
            Err(GuardError::Forbidden("U&".into()))
        );

        // Normal tables, safe generated columns, and a table named `query`
        // still pass.
        assert!(
            ensure_table_ddl_read_only(
                "CREATE TABLE query (a INT, copy INT, b INT GENERATED ALWAYS AS (a * 2) VIRTUAL);"
            )
            .is_ok()
        );
    }
}
