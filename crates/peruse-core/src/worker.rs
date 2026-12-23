//! Runs the engine on a background thread. The user interface never blocks.
//!
//! Two rules keep the scroll fast on a file that is larger than the memory:
//!
//! * **The worker combines the requests.** Each press of a scroll key adds one
//!   page request to the queue. Only the newest request is useful. The worker
//!   therefore reads the full queue and removes the requests that a newer
//!   request replaces. The engine never falls behind the cursor.
//! * **The worker keeps the epoch.** Each change of the view increases a
//!   counter, the epoch. Each response carries the epoch of its request. The
//!   user interface discards a response with an old epoch. A slow count from
//!   the previous filter can therefore not replace the current count.

use anyhow::Result;
use crossbeam_channel::{bounded, unbounded, Receiver, Sender};
use duckdb::InterruptHandle;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::engine::{ColumnBrief, Engine, OpenOptions};
use crate::meta::FileMeta;
use crate::model::{Column, RowPage, Schema};
use crate::query::{Base, View};
use crate::source::Source;
use crate::sql_guard;
use crate::stats::ColumnStats;

/// A unit of work for the worker thread.
#[derive(Clone, Debug)]
pub enum Request {
    /// Use a new view. The worker answers with the schema, then the first
    /// page, then the row count, in that order.
    SetView {
        epoch: u64,
        view: View,
        limit: u32,
        /// The columns of the first page, as positions in the schema from the
        /// first one up to, and not including, the second one. `None` reads
        /// each column. Refer to [`Engine::page_columns`].
        cols: Option<(usize, usize)>,
    },
    /// Read one page of rows.
    Page {
        epoch: u64,
        view: View,
        schema: Schema,
        offset: u64,
        limit: u32,
        /// The columns of the page, in the same form as in `SetView`.
        cols: Option<(usize, usize)>,
    },
    /// Read one row with the columns of `schema`, for the clipboard.
    ///
    /// A page of a wide file holds the columns near the screen only, and the
    /// key that copies a row copies each column that the grid does not hide.
    Row {
        epoch: u64,
        view: View,
        schema: Schema,
        row: u64,
    },
    /// Calculate the statistics of one column.
    Stats {
        epoch: u64,
        view: View,
        column: Column,
        top_k: u32,
    },
    /// Measure each column that the detail band draws. One request covers every
    /// column, because the band draws them all at the same time.
    Band {
        epoch: u64,
        view: View,
        columns: Vec<Column>,
        /// `true` to measure the count of the different values and the range as
        /// well as the count of the NULL values.
        ///
        /// The compact band draws the share of NULL values alone. The three
        /// other facts each read the whole column, so the mode has to travel
        /// with the request. Without this, the compact band pays the price of
        /// the detailed band on every file that has no Parquet footer.
        values: bool,
    },
    /// Read one cell in full.
    Cell {
        epoch: u64,
        view: View,
        column: String,
        row: u64,
    },
    /// Apply the settings that DuckDB can change while it runs, and give the
    /// values that it uses after the change.
    Configure {
        epoch: u64,
        threads: Option<usize>,
        memory_limit: Option<String>,
    },
    /// Read one complete row as JSON, for the record view.
    RowJson {
        epoch: u64,
        view: View,
        schema: Schema,
        row: u64,
    },
    /// Find the rows that hold a value.
    Search {
        epoch: u64,
        view: View,
        schema: Schema,
        needle: String,
        from: u64,
        /// The number of rows to examine in this call. The limit keeps the
        /// user interface live, and it lets the user stop a search that finds
        /// nothing. The caller moves away from the cursor one part at a time.
        scan: u64,
        limit: u32,
        /// `true` for a backward search, which takes the matches nearest the
        /// end of the range first.
        descending: bool,
    },
    /// Read the metadata of the file.
    Meta {
        epoch: u64,
    },
    /// Copy a CSV file into a table, so that the engine can go directly to
    /// any row.
    Index {
        epoch: u64,
    },
    /// Stop the worker thread.
    Shutdown,
}

impl Request {
    /// Gives the epoch of the request. A shutdown request gets the largest
    /// possible epoch, so that no other request can remove it.
    fn epoch(&self) -> u64 {
        match self {
            Request::SetView { epoch, .. }
            | Request::Page { epoch, .. }
            | Request::Stats { epoch, .. }
            | Request::Band { epoch, .. }
            | Request::Cell { epoch, .. }
            | Request::Row { epoch, .. }
            | Request::RowJson { epoch, .. }
            | Request::Configure { epoch, .. }
            | Request::Search { epoch, .. }
            | Request::Meta { epoch }
            | Request::Index { epoch } => *epoch,
            Request::Shutdown => u64::MAX,
        }
    }

    /// Gives `true` when the answer describes the view, so that a change of the
    /// view makes the request useless. Refer to [`coalesce`].
    fn follows_the_view(&self) -> bool {
        !matches!(
            self,
            Request::Index { .. } | Request::Meta { .. } | Request::Configure { .. }
        )
    }

    /// Gives a number for the kind of the request. A newer request of one kind
    /// replaces an older request of the same kind.
    fn kind(&self) -> u8 {
        match self {
            Request::SetView { .. } => 0,
            Request::Page { .. } => 1,
            Request::Stats { .. } => 2,
            Request::Cell { .. } => 3,
            Request::Search { .. } => 4,
            Request::Meta { .. } => 5,
            Request::Index { .. } => 6,
            Request::RowJson { .. } => 7,
            Request::Configure { .. } => 8,
            Request::Band { .. } => 9,
            Request::Shutdown => 10,
            Request::Row { .. } => 11,
        }
    }

    /// Gives the names of the parts of the screen that wait for the answer.
    /// A request that a cancel does not stop gives no name.
    ///
    /// Each name is the context of an error that a stopped request gives. A
    /// new view waits for its rows and for its count. The metadata and a
    /// change of the settings are short work, and the user did not ask to
    /// lose them, so a cancel lets them run.
    fn cancel_contexts(&self) -> &'static [&'static str] {
        match self {
            Request::SetView { .. } => &["rows", "count"],
            Request::Page { .. } => &["rows"],
            Request::Stats { .. } => &["column stats"],
            Request::Band { .. } => &["column band"],
            Request::Cell { .. } => &["cell"],
            Request::RowJson { .. } => &["record"],
            Request::Row { .. } => &["row"],
            Request::Search { .. } => &["search"],
            Request::Index { .. } => &["indexing"],
            Request::Meta { .. } | Request::Configure { .. } | Request::Shutdown => &[],
        }
    }
}

/// An answer from the worker thread. Each answer carries the epoch of its
/// request.
#[derive(Clone, Debug)]
pub enum Response {
    /// The name and the type of each column.
    Schema { epoch: u64, schema: Schema },
    /// One page of rows.
    Page { epoch: u64, page: RowPage },
    /// The number of rows in the view.
    Count { epoch: u64, total: u64 },
    /// The statistics of one column.
    Stats { epoch: u64, stats: Box<ColumnStats> },
    /// The facts of each column that the detail band draws.
    Band { epoch: u64, briefs: Vec<ColumnBrief> },
    /// The complete value of one cell.
    Cell { epoch: u64, row: u64, column: String, value: Option<String> },
    /// One row with the columns of the request `Row`, as text.
    Row { epoch: u64, row: u64, cells: Vec<Option<String>> },
    /// One complete row as JSON.
    RowJson { epoch: u64, row: u64, json: Option<String> },
    /// The values that DuckDB uses after a change to its settings.
    Configured { epoch: u64, threads: Option<String>, memory_limit: Option<String> },
    /// The offsets of the rows that match, and the part of the view that the
    /// worker examined.
    Search { epoch: u64, hits: Vec<u64>, from: u64, scan: u64 },
    /// The metadata of the file.
    Meta { epoch: u64, meta: Box<FileMeta> },
    /// The worker copied the CSV file into a table.
    Indexed { epoch: u64 },
    /// `true` while the worker has work to do, and `false` when it has none.
    Busy(bool),
    /// A request failed. The worker stays alive.
    Error { epoch: u64, context: String, message: String },
}

/// The longest time that the end of the worker waits for the engine thread.
///
/// The engine thread stops each statement when it receives an interrupt, so it
/// ends in some milliseconds. A read that DuckDB cannot interrupt, such as a
/// read from a network drive that does not answer, can take much longer. The
/// user asked to quit, so the program then goes without the thread, and the
/// system stops the thread with the process.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

/// The longest time that a cancel sends its interrupt again.
///
/// A statement that DuckDB cannot interrupt keeps the batch alive. The cancel
/// then stops after this time, and the user can press Esc again.
const CANCEL_WAIT: Duration = Duration::from_secs(10);

/// What a cancel and the engine thread share.
///
/// DuckDB forgets an interrupt at the start of each statement. One interrupt
/// therefore stops nothing when it arrives between two statements, and it
/// stops one request only when the batch holds more. A cancel therefore
/// counts itself here, and the engine thread does not start a request of a
/// batch that began before the cancel.
#[derive(Default)]
struct Cancel {
    /// The number of cancels so far.
    asked: AtomicU64,
    /// The value of `asked` at the start of the batch that runs now, and
    /// `None` while the engine thread waits. A cancel sends its interrupt
    /// with this lock held, so an interrupt can never reach a later batch.
    batch: Mutex<Option<u64>>,
}

impl Cancel {
    fn batch(&self) -> std::sync::MutexGuard<'_, Option<u64>> {
        // A panic with the lock held leaves a value that is still correct.
        self.batch.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What the caller learns when the file opens, before Peruse draws a frame.
#[derive(Clone, Debug)]
pub struct Opened {
    /// The name and the type of each column.
    pub schema: Schema,
    /// The file or the files behind the view.
    pub source: Source,
    /// `true` when the engine can go directly to any row.
    pub seekable: bool,
    /// The `read_parquet` call or `read_csv` call that reads the file.
    pub read_expr: String,
}

/// A handle to the engine thread: a channel for requests, a channel for
/// responses, and a way to stop a query.
pub struct Worker {
    tx: Sender<Request>,
    rx: Receiver<Response>,
    interrupt: Arc<InterruptHandle>,
    /// `true` after the caller drops the worker. The engine thread then does
    /// no more requests.
    stop: Arc<AtomicBool>,
    cancel: Arc<Cancel>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Worker {
    /// Starts the worker thread, opens the file, and waits for the schema.
    ///
    /// To open a file, the engine reads a Parquet footer or a sample of a CSV
    /// file. This work is fast, so the wait is short. A bad path therefore
    /// gives a plain error on the command line. The terminal does not start
    /// and then stop again.
    pub fn spawn(input: &str, opts: OpenOptions) -> Result<(Worker, Opened)> {
        let (req_tx, req_rx) = unbounded::<Request>();
        let (resp_tx, resp_rx) = unbounded::<Response>();
        let (ready_tx, ready_rx) = bounded::<Result<(Opened, Arc<InterruptHandle>)>>(1);

        let input = input.to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let cancel = Arc::new(Cancel::default());
        let cancel_flag = Arc::clone(&cancel);
        let handle = thread::Builder::new()
            .name("peruse-engine".into())
            .spawn(move || {
                let mut engine = match Engine::open(&input, &opts) {
                    Ok(e) => e,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                // The open operation read the schema already. A second read
                // would run the sniffer of DuckDB again, and on a file of
                // text that is the slow part of an open.
                let opened = Opened {
                    schema: engine.base_schema().clone(),
                    source: engine.source.clone(),
                    seekable: engine.is_seekable(),
                    read_expr: engine.read_expr().to_string(),
                };
                if ready_tx.send(Ok((opened, engine.interrupt_handle()))).is_err() {
                    return;
                }
                run(&mut engine, &req_rx, &resp_tx, &stop_flag, &cancel_flag);
            })?;

        let (opened, interrupt) = ready_rx.recv()??;
        Ok((
            Worker {
                tx: req_tx,
                rx: resp_rx,
                interrupt,
                stop,
                cancel,
                handle: Some(handle),
            },
            opened,
        ))
    }

    /// Starts the worker on a local copy of a file from a network drive.
    ///
    /// The engine reads the copy, and each text that the user sees names the
    /// source: the title bar, the read expression of the metadata panel, the
    /// list of files and each error message. The field
    /// [`Source::local_copy`] holds the path of the copy for the panel.
    /// Refer to [`crate::cache`].
    pub fn spawn_local(copy: &crate::cache::LocalCopy, opts: OpenOptions) -> Result<(Worker, Opened)> {
        let rw = copy.rewrite();
        let (mut worker, mut opened) =
            Worker::spawn(&copy.input, opts).map_err(|e| rw.apply_error(&e))?;
        opened.source.input = rw.origin.clone();
        opened.source.local_copy = Some(rw.local.clone());
        opened.read_expr = rw.apply(&opened.read_expr);

        // The responses go through a second thread that changes each path of
        // the copy back to the path of the source. The worker and its loop
        // therefore stay the same for a copy and for a file in place. The
        // thread stops when the worker thread stops and closes its channel.
        let (tx, rx) = unbounded::<Response>();
        let inner = std::mem::replace(&mut worker.rx, rx);
        thread::Builder::new()
            .name("peruse-names".into())
            .spawn(move || {
                for r in inner {
                    if tx.send(name_source(&rw, r)).is_err() {
                        return;
                    }
                }
            })?;
        Ok((worker, opened))
    }

    /// Sends one request to the worker thread.
    pub fn send(&self, req: Request) {
        // A closed channel shows that the worker thread stopped. The user
        // interface reports the failure through the request that it waits on.
        let _ = self.tx.send(req);
    }

    /// Gives the channel of responses. The event loop waits on this channel.
    pub fn responses(&self) -> &Receiver<Response> {
        &self.rx
    }

    /// Stops the work that runs now: the statement that runs, the other
    /// statements of its request, and each request behind it in the batch.
    ///
    /// Each request that stops gives an error, and the user interface shows a
    /// message about the cancellation. A request that the caller sends after
    /// the cancel runs as usual.
    ///
    /// The function does not wait. A short thread sends the interrupt again
    /// until the batch ends, because DuckDB forgets an interrupt at the start
    /// of each statement.
    pub fn cancel(&self) {
        let target = self.cancel.asked.fetch_add(1, Ordering::SeqCst) + 1;
        let cancel = Arc::clone(&self.cancel);
        let interrupt = Arc::clone(&self.interrupt);
        let _ = thread::Builder::new().name("peruse-cancel".into()).spawn(move || {
            let deadline = Instant::now() + CANCEL_WAIT;
            while Instant::now() < deadline {
                {
                    let batch = cancel.batch();
                    match *batch {
                        Some(start) if start < target => interrupt.interrupt(),
                        // The batch ended, or it started after the cancel.
                        _ => return,
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
        });
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // The flag stops each request that waits in the batch of the engine
        // thread. The interrupt stops the statement that runs now.
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.tx.send(Request::Shutdown);
        let Some(h) = self.handle.take() else { return };
        // DuckDB forgets an interrupt at the start of each statement. An
        // interrupt that arrives between two statements of one request
        // therefore stops nothing, so the loop sends it again until the
        // thread ends.
        let deadline = Instant::now() + SHUTDOWN_WAIT;
        while !h.is_finished() {
            if Instant::now() >= deadline {
                // Leave the thread. It ends with the process.
                return;
            }
            self.interrupt.interrupt();
            thread::sleep(Duration::from_millis(5));
        }
        let _ = h.join();
    }
}

/// Changes each path of a local copy in a response to the path of the source.
///
/// Two responses can hold a path: the metadata, which lists the files and
/// the read call of the CSV sniffer, and an error, which DuckDB writes with
/// the path that it read.
fn name_source(rw: &crate::cache::Rewrite, r: Response) -> Response {
    match r {
        Response::Meta { epoch, mut meta } => {
            for f in &mut meta.files {
                f.path = rw.apply(&f.path);
            }
            if let Some(c) = &mut meta.csv {
                c.prompt = rw.apply(&c.prompt);
            }
            Response::Meta { epoch, meta }
        }
        Response::Error { epoch, context, message } => Response::Error {
            epoch,
            context: rw.apply(&context),
            message: rw.apply(&message),
        },
        other => other,
    }
}

/// Removes the requests that Peruse no longer needs, and keeps the others.
fn coalesce(mut batch: Vec<Request>) -> Vec<Request> {
    if batch.iter().any(|r| matches!(r, Request::Shutdown)) {
        return vec![Request::Shutdown];
    }
    // A request from an old view is work with no result, because the user
    // interface discards the response.
    //
    // The index is the one exception. It builds a table of the row positions
    // of the file, and that table has no connection to the view. A start with
    // `--filter` sends the index request and then changes the view, and
    // without this exception the index would never be built at all.
    let newest = batch.iter().map(Request::epoch).filter(|g| *g != u64::MAX).max();
    if let Some(newest) = newest {
        batch.retain(|r| r.epoch() == newest || !r.follows_the_view());
    }
    // In the newest epoch, keep the last request of each kind.
    let mut out: Vec<Request> = Vec::new();
    for req in batch {
        match out.iter().position(|r| r.kind() == req.kind()) {
            Some(i) => out[i] = req,
            None => out.push(req),
        }
    }
    out
}

/// The main loop of the worker thread.
fn run(
    engine: &mut Engine,
    rx: &Receiver<Request>,
    tx: &Sender<Response>,
    stop: &AtomicBool,
    cancel: &Cancel,
) {
    loop {
        // Wait for the first request, then take each request behind it. A key
        // that the user holds down therefore does not build a long queue.
        let Ok(first) = rx.recv() else { return };
        let mut batch = vec![first];
        while let Ok(more) = rx.try_recv() {
            batch.push(more);
        }
        let batch = coalesce(batch);
        if batch.iter().any(|r| matches!(r, Request::Shutdown)) {
            return;
        }

        if tx.send(Response::Busy(true)).is_err() {
            return;
        }
        let start = {
            let mut b = cancel.batch();
            let start = cancel.asked.load(Ordering::SeqCst);
            *b = Some(start);
            start
        };
        for req in batch {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            // The user cancelled this batch. Each request that reads the data
            // gives an error, so the part of the screen that waits for it does
            // not wait for ever.
            let contexts = req.cancel_contexts();
            if cancel.asked.load(Ordering::SeqCst) != start && !contexts.is_empty() {
                for context in contexts {
                    if fail(tx, req.epoch(), context, "cancelled").is_err() {
                        return;
                    }
                }
                continue;
            }
            if handle(engine, req, tx).is_err() {
                return;
            }
        }
        *cancel.batch() = None;
        if tx.send(Response::Busy(false)).is_err() {
            return;
        }
    }
}

/// Reports a failure to the user interface and keeps the worker alive.
///
/// A bad filter expression is a usual event. The previous view stays on the
/// screen, and the user can correct the expression.
fn fail(tx: &Sender<Response>, epoch: u64, context: &str, e: impl std::fmt::Display) -> Result<(), ()> {
    tx.send(Response::Error {
        epoch,
        context: context.to_string(),
        message: e.to_string(),
    })
    .map_err(|_| ())
}

/// Checks both user-supplied SQL fields of a [`View`] before it reaches the
/// engine.
///
/// A view holds user text in two places: a custom SQL query in `Base::Sql`,
/// and an optional `WHERE` predicate in `filter`. Every request that accepts
/// a [`View`] runs this guard, so no unchecked view reaches the engine even
/// when a caller bypasses `SetView`.
fn guard_view(view: &View) -> Result<(), (&'static str, sql_guard::GuardError)> {
    if let Base::Sql(sql) = &view.base {
        sql_guard::ensure_read_only(sql).map_err(|e| ("query", e))?;
    }
    if let Some(filter) = &view.filter {
        sql_guard::ensure_safe_predicate(filter).map_err(|e| ("filter", e))?;
    }
    Ok(())
}

/// Does the work of one request and sends the response or the error.
///
/// The function gives `Err(())` only when the worker must stop.
fn handle(engine: &mut Engine, req: Request, tx: &Sender<Response>) -> Result<(), ()> {
    match req {
        Request::Shutdown => Err(()),

        Request::SetView { epoch, view, limit, cols } => {
            if let Err((context, e)) = guard_view(&view) {
                return fail(tx, epoch, context, e);
            }
            let schema = match engine.describe(&view) {
                Ok(s) => s,
                Err(e) => return fail(tx, epoch, "schema", e),
            };
            tx.send(Response::Schema { epoch, schema: schema.clone() }).map_err(|_| ())?;

            match engine.page_columns(&view, &schema, cols, limit, 0) {
                Ok(page) => tx.send(Response::Page { epoch, page }).map_err(|_| ())?,
                Err(e) => return fail(tx, epoch, "rows", e),
            }
            // Count the rows last. The count is the one part that can need a
            // full scan, and the user can use the grid before it arrives.
            match engine.count(&view) {
                Ok(total) => tx.send(Response::Count { epoch, total }).map_err(|_| ())?,
                Err(e) => return fail(tx, epoch, "count", e),
            }
            Ok(())
        }

        Request::Page { epoch, view, schema, offset, limit, cols } => {
            if let Err((context, e)) = guard_view(&view) {
                return fail(tx, epoch, context, e);
            }
            match engine.page_columns(&view, &schema, cols, limit, offset) {
                Ok(page) => tx.send(Response::Page { epoch, page }).map_err(|_| ()),
                Err(e) => fail(tx, epoch, "rows", e),
            }
        }

        Request::Row { epoch, view, schema, row } => {
            if let Err((context, e)) = guard_view(&view) {
                return fail(tx, epoch, context, e);
            }
            match engine.page(&view, &schema, 1, row) {
                Ok(page) => {
                    let cells = (0..page.ncols)
                        .map(|c| page.cell(0, c).map(str::to_string))
                        .collect();
                    tx.send(Response::Row { epoch, row, cells }).map_err(|_| ())
                }
                Err(e) => fail(tx, epoch, "row", e),
            }
        }

        Request::Stats { epoch, view, column, top_k } => {
            if let Err((context, e)) = guard_view(&view) {
                return fail(tx, epoch, context, e);
            }
            match engine.column_stats(&view, &column, top_k) {
                Ok(stats) => tx
                    .send(Response::Stats { epoch, stats: Box::new(stats) })
                    .map_err(|_| ()),
                Err(e) => fail(tx, epoch, "column stats", e),
            }
        }

        Request::Band { epoch, view, columns, values } => {
            if let Err((context, e)) = guard_view(&view) {
                return fail(tx, epoch, context, e);
            }
            match engine.column_band(&view, &columns, values) {
                Ok(briefs) => tx.send(Response::Band { epoch, briefs }).map_err(|_| ()),
                Err(e) => fail(tx, epoch, "column band", e),
            }
        }

        Request::Configure { epoch, threads, memory_limit } => {
            match engine.apply_settings(threads, memory_limit.as_deref()) {
                Ok(()) => tx
                    .send(Response::Configured {
                        epoch,
                        threads: engine.current_setting("threads"),
                        memory_limit: engine.current_setting("memory_limit"),
                    })
                    .map_err(|_| ()),
                Err(e) => fail(tx, epoch, "settings", e),
            }
        }
        Request::RowJson { epoch, view, schema, row } => {
            if let Err((context, e)) = guard_view(&view) {
                return fail(tx, epoch, context, e);
            }
            match engine.row_json(&view, &schema, row) {
                Ok(json) => tx
                    .send(Response::RowJson { epoch, row, json })
                    .map_err(|_| ()),
                Err(e) => fail(tx, epoch, "record", e),
            }
        }
        Request::Cell { epoch, view, column, row } => {
            if let Err((context, e)) = guard_view(&view) {
                return fail(tx, epoch, context, e);
            }
            match engine.cell(&view, &column, row) {
                Ok(value) => tx
                    .send(Response::Cell { epoch, row, column, value })
                    .map_err(|_| ()),
                Err(e) => fail(tx, epoch, "cell", e),
            }
        }

        Request::Search { epoch, view, schema, needle, from, scan, limit, descending } => {
            if let Err((context, e)) = guard_view(&view) {
                return fail(tx, epoch, context, e);
            }
            match engine.search(&view, &schema, &needle, from, scan, limit, descending) {
                Ok(hits) => tx
                    .send(Response::Search { epoch, hits, from, scan })
                    .map_err(|_| ()),
                Err(e) => fail(tx, epoch, "search", e),
            }
        }

        Request::Meta { epoch } => match engine.file_meta() {
            Ok(meta) => tx
                .send(Response::Meta { epoch, meta: Box::new(meta) })
                .map_err(|_| ()),
            Err(e) => fail(tx, epoch, "metadata", e),
        },

        Request::Index { epoch } => match engine.materialize() {
            Ok(()) => tx.send(Response::Indexed { epoch }).map_err(|_| ()),
            Err(e) => fail(tx, epoch, "indexing", e),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(epoch: u64, offset: u64) -> Request {
        Request::Page {
            epoch,
            view: View::default(),
            schema: Schema::default(),
            offset,
            limit: 50,
            cols: None,
        }
    }

    #[test]
    fn an_index_request_survives_a_change_of_the_view() {
        // `App::new` asks for the index, and a start with `--filter` then
        // changes the view immediately. The index describes the file and not
        // the view, so it must not go away with the old epoch. Without this
        // rule, the table is never built, no response ever arrives, and the
        // note "press I to index" stays on the screen for the whole session.
        let out = coalesce(vec![
            Request::Index { epoch: 1 },
            Request::SetView {
                epoch: 2,
                view: View::default(),
                limit: 50,
                cols: None,
            },
        ]);
        assert!(
            out.iter().any(|r| matches!(r, Request::Index { .. })),
            "the index request went away: {out:?}"
        );
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn a_page_request_from_an_old_view_still_goes_away() {
        let out = coalesce(vec![page(1, 0), page(2, 500)]);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], Request::Page { epoch: 2, .. }));
    }

    #[test]
    fn a_burst_of_scrolling_collapses_to_the_last_page() {
        let out = coalesce(vec![page(1, 0), page(1, 50), page(1, 100)]);
        assert_eq!(out.len(), 1);
        match &out[0] {
            Request::Page { offset, .. } => assert_eq!(*offset, 100, "newest wins"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn stale_generations_are_dropped_entirely() {
        let out = coalesce(vec![page(1, 0), page(2, 0), Request::Meta { epoch: 2 }]);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|r| r.epoch() == 2));
    }

    #[test]
    fn different_kinds_in_one_generation_all_survive() {
        let out = coalesce(vec![
            page(3, 0),
            Request::Meta { epoch: 3 },
            Request::Index { epoch: 3 },
        ]);
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn ordering_within_a_generation_is_preserved() {
        let out = coalesce(vec![
            Request::Meta { epoch: 1 },
            page(1, 10),
            page(1, 20),
        ]);
        // The metadata request stays first. The newer page request takes the
        // position of the older page request.
        assert!(matches!(out[0], Request::Meta { .. }));
        match &out[1] {
            Request::Page { offset, .. } => assert_eq!(*offset, 20),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_band_request_replaces_only_an_older_band_request() {
        // A scroll to the side gives a new set of columns, and only the newest
        // set is on the screen. The page request must survive beside it: the
        // rows and the band are two different answers.
        let band = |epoch: u64, name: &str| Request::Band {
            epoch,
            view: View::default(),
            columns: vec![Column::new(name, "BIGINT", false)],
            values: false,
        };
        let out = coalesce(vec![page(4, 0), band(4, "a"), band(4, "b")]);
        assert_eq!(out.len(), 2);
        assert!(matches!(out[0], Request::Page { .. }));
        match &out[1] {
            Request::Band { columns, .. } => assert_eq!(columns[0].name, "b", "newest wins"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn shutdown_pre_empts_everything() {
        let out = coalesce(vec![page(9, 0), Request::Shutdown, page(9, 50)]);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], Request::Shutdown));
    }

    #[test]
    fn shutdown_alone_does_not_filter_itself_out() {
        let out = coalesce(vec![Request::Shutdown]);
        assert_eq!(out.len(), 1);
    }

    /// Writes a small CSV file and starts a worker on it.
    fn worker_on_csv(tag: &str) -> Worker {
        let dir = std::env::temp_dir().join(format!("peruse-worker-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.csv");
        std::fs::write(&path, "id,name\n1,alice\n2,bob\n").unwrap();
        Worker::spawn(path.to_str().unwrap(), OpenOptions::default())
            .expect("the worker did not open the file")
            .0
    }

    #[test]
    fn the_end_of_the_program_stops_each_request_in_the_queue() {
        // The user quits while the worker has a batch of slow requests. One
        // interrupt stops the statement that runs now, and DuckDB forgets an
        // interrupt at the start of the next statement. Before this test, the
        // drop sent one interrupt and then waited for the rest of the batch,
        // so the program stayed on the screen for each slow request after
        // the first.
        let dir = std::env::temp_dir().join("peruse-worker-quit");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.csv");
        std::fs::write(&path, "id\n1\n").unwrap();
        let opts = OpenOptions { threads: Some(2), ..OpenOptions::default() };
        let worker = Worker::spawn(path.to_str().unwrap(), opts).unwrap().0;

        // Each of these statements reads some thousand million rows.
        let slow = View {
            base: Base::Sql(
                "SELECT count(*) AS n FROM range(4000000000) t(i) WHERE hash(i) % 7 = 3".into(),
            ),
            ..View::default()
        };
        let n = Column::new("n", "BIGINT", false);
        worker.send(Request::SetView { epoch: 1, view: slow.clone(), limit: 50, cols: None });
        worker.send(Request::Stats { epoch: 1, view: slow.clone(), column: n.clone(), top_k: 0 });
        worker.send(Request::Band { epoch: 1, view: slow, columns: vec![n], values: true });
        loop {
            match worker.responses().recv_timeout(std::time::Duration::from_secs(30)) {
                Ok(Response::Busy(true)) => break,
                Ok(_) => {}
                Err(e) => panic!("the worker did not start: {e}"),
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(300));

        let (done_tx, done_rx) = bounded::<()>(1);
        std::thread::spawn(move || {
            drop(worker);
            let _ = done_tx.send(());
        });
        assert!(
            done_rx.recv_timeout(std::time::Duration::from_secs(8)).is_ok(),
            "the end of the worker waited for the slow requests"
        );
    }

    #[test]
    fn one_cancel_stops_each_slow_request_of_the_batch() {
        // The user opens a panel on a large file, and the worker gets a batch
        // of slow requests. Before this test, Esc sent one interrupt. It
        // stopped the statement that ran, and each request behind it then ran
        // to the end, so the user had to press Esc once for each request. An
        // interrupt between two statements of one request stopped nothing.
        let dir = std::env::temp_dir().join("peruse-worker-cancel");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.csv");
        std::fs::write(&path, "id\n1\n").unwrap();
        let opts = OpenOptions { threads: Some(2), ..OpenOptions::default() };
        let worker = Worker::spawn(path.to_str().unwrap(), opts).unwrap().0;

        let slow = View {
            base: Base::Sql(
                "SELECT count(*) AS n FROM range(4000000000) t(i) WHERE hash(i) % 7 = 3".into(),
            ),
            ..View::default()
        };
        let n = Column::new("n", "BIGINT", false);
        worker.send(Request::SetView { epoch: 1, view: slow.clone(), limit: 50, cols: None });
        worker.send(Request::Stats { epoch: 1, view: slow.clone(), column: n.clone(), top_k: 0 });
        worker.send(Request::Band { epoch: 1, view: slow.clone(), columns: vec![n], values: true });
        let wait = std::time::Duration::from_secs(30);
        loop {
            match worker.responses().recv_timeout(wait) {
                Ok(Response::Busy(true)) => break,
                Ok(_) => {}
                Err(e) => panic!("the worker did not start: {e}"),
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(300));

        worker.cancel();
        let t0 = std::time::Instant::now();
        let mut stopped = Vec::new();
        loop {
            match worker.responses().recv_timeout(std::time::Duration::from_secs(8)) {
                Ok(Response::Busy(false)) => break,
                Ok(Response::Error { context, .. }) => stopped.push(context),
                Ok(_) => {}
                Err(_) => panic!("one cancel did not stop the batch; stopped so far: {stopped:?}"),
            }
        }
        assert!(t0.elapsed() < std::time::Duration::from_secs(5), "{:?}", t0.elapsed());
        assert!(stopped.iter().any(|c| c == "column stats"), "{stopped:?}");
        assert!(stopped.iter().any(|c| c == "column band"), "{stopped:?}");

        // A request after the cancel runs as usual.
        let quick = View { base: Base::Sql("SELECT 42 AS n".into()), ..View::default() };
        worker.send(Request::SetView { epoch: 2, view: quick, limit: 50, cols: None });
        loop {
            match worker.responses().recv_timeout(wait) {
                Ok(Response::Count { epoch: 2, total }) => {
                    assert_eq!(total, 1);
                    break;
                }
                Ok(Response::Error { context, message, .. }) => {
                    panic!("a request after the cancel failed: {context}: {message}")
                }
                Ok(_) => {}
                Err(e) => panic!("no count after the cancel: {e}"),
            }
        }
    }

    #[test]
    fn a_filter_that_writes_never_reaches_the_engine() {
        // The front end checks the filter while the user types it. This test
        // goes past the front end, as a caller of the library can, and the
        // worker must still refuse the filter. The filter goes into a
        // `WHERE (...)` part, so the guard for a statement does not see it.
        let worker = worker_on_csv("filter-guard");
        worker.send(Request::SetView {
            epoch: 1,
            view: View {
                filter: Some("id IN (DELETE FROM src RETURNING id)".into()),
                ..View::default()
            },
            limit: 50,
            cols: None,
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut failure = None;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match worker.responses().recv_timeout(left) {
                Ok(Response::Error { context, message, .. }) => {
                    failure = Some((context, message));
                }
                // The worker answers a view that it accepts with these three.
                // None of them can come, because the guard stops the request
                // before the worker gives the view to the engine.
                Ok(Response::Schema { .. } | Response::Page { .. } | Response::Count { .. }) => {
                    panic!("the worker gave the view to the engine");
                }
                Ok(Response::Busy(false)) => break,
                Ok(_) => {}
                Err(e) => panic!("the worker gave no answer: {e}"),
            }
        }

        // The user sees `context: message` on the status line, so the message
        // must name the word that Peruse refuses.
        let (context, message) = failure.expect("the worker accepted a filter that writes");
        assert_eq!(context, "filter");
        assert!(message.contains("DELETE"), "{message}");
        assert!(message.contains("read-only"), "{message}");
    }

    #[test]
    fn a_metadata_request_survives_a_change_of_the_view() {
        // The user interface asks for the metadata one time in a session, and
        // it sets a latch when it asks. A sort that the user starts before the
        // worker reads the queue changes the epoch. Without this rule, the
        // request went away, no answer and no error came, and the metadata
        // panel and the detail band of a Parquet file stayed empty for the
        // whole session.
        let out = coalesce(vec![
            Request::Meta { epoch: 1 },
            Request::SetView {
                epoch: 2,
                view: View::default(),
                limit: 50,
                cols: None,
            },
        ]);
        assert!(
            out.iter().any(|r| matches!(r, Request::Meta { .. })),
            "the metadata request went away: {out:?}"
        );
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn a_change_of_the_settings_survives_a_change_of_the_view() {
        // The settings belong to the connection, and not to the view.
        let out = coalesce(vec![
            Request::Configure {
                epoch: 1,
                threads: Some(2),
                memory_limit: None,
            },
            page(2, 0),
        ]);
        assert!(
            out.iter().any(|r| matches!(r, Request::Configure { threads: Some(2), .. })),
            "the change of the settings went away: {out:?}"
        );
    }

    #[test]
    fn the_end_of_the_worker_stops_each_request_in_the_queue() {
        // Each request here reads one million million rows, which takes some
        // minutes. The end of the worker must not wait for them. A single
        // interrupt stopped the first one only: DuckDB clears an interrupt
        // when the next statement starts, so the request behind it then ran
        // to its end, and the program did not stop when the user quit.
        let dir = std::env::temp_dir().join("peruse-worker-drop-queue");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.csv");
        std::fs::write(&path, "id\n1\n").unwrap();
        // One thread keeps the cost of this test small on a shared machine.
        let opts = OpenOptions {
            threads: Some(1),
            ..OpenOptions::default()
        };
        let (worker, _) = Worker::spawn(path.to_str().unwrap(), opts).unwrap();

        let slow = View {
            base: Base::Sql("SELECT i FROM range(1000000000000) t(i) WHERE i < 0".into()),
            ..View::default()
        };
        worker.send(Request::SetView { epoch: 1, view: slow.clone(), limit: 50, cols: None });
        worker.send(Request::Band {
            epoch: 1,
            view: slow.clone(),
            columns: vec![Column::new("i", "BIGINT", false)],
            values: false,
        });
        worker.send(Request::Stats {
            epoch: 1,
            view: slow,
            column: Column::new("i", "BIGINT", false),
            top_k: 0,
        });
        // Wait until the worker is inside the first slow statement.
        loop {
            match worker.responses().recv_timeout(std::time::Duration::from_secs(30)) {
                Ok(Response::Schema { .. }) => break,
                Ok(_) => {}
                Err(e) => panic!("the worker gave no schema: {e}"),
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));

        let (done_tx, done_rx) = bounded::<()>(1);
        std::thread::spawn(move || {
            drop(worker);
            let _ = done_tx.send(());
        });
        assert!(
            done_rx.recv_timeout(std::time::Duration::from_secs(20)).is_ok(),
            "the end of the worker waited for the slow requests in the queue"
        );
    }

    /// A probe that treats one local directory as a network drive.
    struct ShareProbe(std::path::PathBuf);

    impl crate::remote::Probe for ShareProbe {
        fn is_remote(&self, path: &std::path::Path) -> bool {
            let full = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            full(path).starts_with(full(&self.0))
        }
        fn free_bytes(&self, _dir: &std::path::Path) -> Option<u64> {
            Some(u64::MAX / 4)
        }
    }

    /// Waits for the first response that the test wants, and gives it.
    fn wait_for(w: &Worker, want: impl Fn(&Response) -> bool) -> Response {
        let deadline = std::time::Duration::from_secs(30);
        loop {
            let r = w.responses().recv_timeout(deadline).expect("no response from the worker");
            if let Response::Error { context, message, .. } = &r {
                panic!("{context}: {message}");
            }
            if want(&r) {
                return r;
            }
        }
    }

    #[test]
    fn a_file_on_a_share_opens_from_its_local_copy_and_names_the_share() {
        use crate::cache::{plan, Plan, Policy, Settings};
        let base = std::env::temp_dir().join(format!("peruse-worker-share-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let share = base.join("share");
        let cache = base.join("cache");
        std::fs::create_dir_all(&share).unwrap();
        let file = share.join("sales.csv");
        let mut text = String::from("id,region\n");
        for i in 0..500 {
            text.push_str(&format!("{i},{}\n", ["EU", "US"][i % 2]));
        }
        std::fs::write(&file, &text).unwrap();
        let input = file.to_str().unwrap().to_string();
        let settings = Settings {
            policy: Policy::Auto,
            min_bytes: 0,
            max_bytes: 1 << 30,
            dir: Some(cache.clone()),
        };
        let probe = ShareProbe(share.clone());

        let Plan::Copy(job) = plan(&input, &settings, &probe) else {
            panic!("a file on the share must get a copy");
        };
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let copy = job.run(&mut |_| {}, &cancel, &probe).unwrap();
        // The copy is the file that the engine reads, and the source stays as
        // it was.
        assert!(copy.input.starts_with(&*cache.to_string_lossy()), "{}", copy.input);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);

        let (w, opened) = Worker::spawn_local(&copy, OpenOptions::default()).unwrap();
        assert_eq!(opened.source.input, input, "the title names the share");
        assert_eq!(opened.source.local_copy.as_deref(), Some(copy.input.as_str()));
        let share_fwd = input.replace('\\', "/");
        let cache_fwd = cache.to_string_lossy().replace('\\', "/");
        assert!(opened.read_expr.contains(&share_fwd), "{}", opened.read_expr);
        assert!(!opened.read_expr.contains(&cache_fwd), "{}", opened.read_expr);
        assert_eq!(opened.schema.len(), 2);

        // The rows come from the copy.
        w.send(Request::SetView { epoch: 1, view: View::default(), limit: 50, cols: None });
        match wait_for(&w, |r| matches!(r, Response::Count { .. })) {
            Response::Count { total, .. } => assert_eq!(total, 500),
            _ => unreachable!(),
        }
        // The metadata names the share, and not the cache.
        w.send(Request::Meta { epoch: 1 });
        match wait_for(&w, |r| matches!(r, Response::Meta { .. })) {
            Response::Meta { meta, .. } => {
                assert_eq!(meta.files.len(), 1);
                assert_eq!(meta.files[0].path, share_fwd);
                if let Some(c) = &meta.csv {
                    assert!(!c.prompt.contains(&cache_fwd), "{}", c.prompt);
                }
            }
            _ => unreachable!(),
        }
        // An error that names the copy names the share instead.
        let rw = copy.rewrite();
        let e = anyhow::anyhow!("IO Error: cannot read {}", copy.input.replace('\\', "/"))
            .context(format!("opening {}", copy.input));
        let back = format!("{:#}", rw.apply_error(&e));
        assert!(!back.contains(&cache_fwd) && !back.contains(&*cache.to_string_lossy()), "{back}");
        assert!(back.contains(&input) && back.contains(&share_fwd), "{back}");
        drop(w);
        drop(copy);

        // The next session reads the same copy, with no copy at all.
        assert!(matches!(plan(&input, &settings, &probe), Plan::Ready(_)));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn every_view_request_enforces_the_read_only_guard() {
        let worker = worker_on_csv("all-view-guards");
        let col = Column::new("id", "BIGINT", false);
        let schema = Schema { columns: vec![col.clone()] };

        let cases = [
            (
                "query",
                View {
                    base: Base::Sql("DROP TABLE src".into()),
                    ..View::default()
                },
            ),
            (
                "filter",
                View {
                    filter: Some("1=1; DROP TABLE src".into()),
                    ..View::default()
                },
            ),
        ];

        let mut epoch = 1u64;
        for (expected_ctx, view) in cases {
            let requests = vec![
                Request::Page {
                    epoch,
                    view: view.clone(),
                    schema: schema.clone(),
                    offset: 0,
                    limit: 10,
                    cols: None,
                },
                Request::Row {
                    epoch: epoch + 1,
                    view: view.clone(),
                    schema: schema.clone(),
                    row: 0,
                },
                Request::Stats {
                    epoch: epoch + 2,
                    view: view.clone(),
                    column: col.clone(),
                    top_k: 5,
                },
                Request::Band {
                    epoch: epoch + 3,
                    view: view.clone(),
                    columns: vec![col.clone()],
                    values: true,
                },
                Request::RowJson {
                    epoch: epoch + 4,
                    view: view.clone(),
                    schema: schema.clone(),
                    row: 0,
                },
                Request::Cell {
                    epoch: epoch + 5,
                    view: view.clone(),
                    column: "id".into(),
                    row: 0,
                },
                Request::Search {
                    epoch: epoch + 6,
                    view: view.clone(),
                    schema: schema.clone(),
                    needle: "1".into(),
                    from: 0,
                    scan: 10,
                    limit: 5,
                    descending: false,
                },
            ];
            epoch += 10;

            for req in requests {
                let req_epoch = req.epoch();
                worker.send(req);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                let mut got_err = None;
                loop {
                    let left = deadline.saturating_duration_since(std::time::Instant::now());
                    match worker.responses().recv_timeout(left) {
                        Ok(Response::Error { epoch: e, context, message }) if e == req_epoch => {
                            got_err = Some((context, message));
                        }
                        Ok(Response::Busy(false)) => break,
                        Ok(Response::Busy(true)) => {}
                        Ok(other) => {
                            panic!("hostile view was not rejected for epoch {req_epoch}: {other:?}")
                        }
                        Err(e) => panic!("worker timed out waiting for guard error: {e}"),
                    }
                }
                let (ctx, msg) = got_err.expect("expected guard error response");
                assert_eq!(ctx, expected_ctx, "wrong context for epoch {req_epoch}: {msg}");
            }
        }
    }
}
