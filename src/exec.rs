//! Executing a compiled [`Plan`] over CSV input.
//!
//! This is the single-threaded baseline. A plan that is a single transform
//! stage streams chunk-by-chunk with borrowed rows (zero-copy); a plan with a
//! `sort` (or otherwise multiple stages) materializes rows as owned values and
//! runs stage by stage. Parallelism and external-merge sort are layered on in
//! later modules.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::thread;

use crossbeam_channel::bounded;
use foldhash::{HashMap, HashMapExt, HashSet, HashSetExt};
use memchr::memchr;

use crate::chart;
use crate::color::{self, Color, Depth, Rgb, Style};
use crate::csv;
use crate::error::Error;
use crate::field::{self, Field};
use crate::pattern;
use crate::plan::{
    AddPos, AggFunc, BoolExpr, CmpMode, CmpOp, ColorRule, ColorScope, ContextStmt, EvalCtx,
    GraphOpts, GraphSpec, GroupStmt, JoinStmt, OutputFormat, Plan, SortMode, SortStmt, Stage,
    StatsStmt, Stmt, SuffixStmt, TableOpts, ValExpr, apply_stmts, stmts_keep_cells,
};
use crate::progress::{Counted, Progress};
use crate::sort::{self, LineFormat, Sorter};
use crate::stats::ColStats;
use unicode_width::UnicodeWidthStr;

/// Visible (terminal) width of `s` in columns: CJK/wide glyphs count as 2,
/// zero-width/combining marks as 0. Used so `fmt` aligns by what's displayed,
/// not by `chars().count()`. (ANSI escapes never reach here — alignment is
/// computed on the uncoloured text.) Printable ASCII, one column a byte, is
/// counted without the Unicode tables.
#[inline]
fn vis_width(s: &str) -> usize {
    if s.bytes().all(|b| matches!(b, b' '..=b'~')) {
        s.len()
    } else {
        UnicodeWidthStr::width(s)
    }
}

/// An owned row, detached from any chunk buffer (used by the in-memory
/// multi-sort fallback).
type OwnedRow = Vec<Field<'static>>;

/// Knobs for a run: chunk size, worker count, and where sort spills its temp
/// files.
#[derive(Clone, Debug)]
pub struct RunOpts {
    pub chunk_size: usize,
    pub threads: usize,
    pub temp_dir: PathBuf,
    pub sort_buffer: usize,
    /// The bytes of a file each shard of a sharded `stats` or `agg` covers
    /// (see [`DEFAULT_SHARD_BYTES`]).
    pub shard_bytes: u64,
}

/// A sharded reduction's shard size unless told otherwise. Shards follow the
/// file's size, not the worker count, so a float sum comes out the same
/// whatever `-n` is.
pub const DEFAULT_SHARD_BYTES: u64 = 8 << 20;

/// The most shards a file's `agg` takes when it adds floats (see
/// [`run_file`]).
const MAX_FLOAT_AGG_SHARDS: usize = 16;

/// A seekable input file: its path, and where its data lies, from
/// `data_start` (past the header line, if it has one) to its `len`.
#[derive(Clone, Copy, Debug)]
pub struct InputFile<'a> {
    pub path: &'a Path,
    pub data_start: u64,
    pub len: u64,
}

/// Read and parse the header line from `input`.
pub fn read_header<R: BufRead>(input: &mut R) -> Result<Vec<String>, Error> {
    let mut line = Vec::new();
    input.read_until(b'\n', &mut line)?;
    if line.is_empty() {
        return Err(Error::Other("input is empty (no header line)".into()));
    }
    let text = std::str::from_utf8(&line)
        .map_err(|e| Error::Other(format!("header is not valid UTF-8: {e}")))?;
    let text = text.strip_suffix('\n').unwrap_or(text);
    Ok(csv::parse_header(text))
}

/// Read the next chunk: up to `size` bytes, extended to the end of the current
/// line so a chunk never splits a row. Returns `None` at end of input.
fn next_chunk<R: BufRead>(input: &mut R, size: usize) -> Result<Option<String>, Error> {
    let mut buf = vec![0u8; size];
    let n = read_fully(input, &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    buf.truncate(n);
    if n == size {
        input.read_until(b'\n', &mut buf)?;
    }
    let chunk = String::from_utf8(buf)
        .map_err(|e| Error::Other(format!("input is not valid UTF-8: {e}")))?;
    Ok(Some(chunk))
}

/// Like [`next_chunk`], but returns as soon as the reader yields *any* data
/// (a single `read`, then completed to a line boundary) instead of blocking
/// until `size` bytes arrive. The streaming paths (`head` and a lone transform)
/// read through this so they emit promptly on a slow or unbounded stream rather
/// than waiting to fill a whole chunk that may never come — `head` could stop
/// early but would block (see the head regression test), and a streaming
/// `select`/`cols` would withhold all output until a megabyte accumulated.
/// (`sort` and the in-memory fallback must read all input first, so they stay
/// on the throughput-batched [`next_chunk`].)
fn next_chunk_available<'b, R: BufRead>(
    input: &mut R,
    size: usize,
    space: &'b mut ChunkSpace,
) -> Result<Option<&'b str>, Error> {
    let ChunkSpace { buf, rest } = space;
    if buf.len() < size {
        // Fresh zeroed memory, which the system maps only as the reads fill
        // it, so a large `--chunk-size` costs no more than the input.
        *buf = vec![0; size];
    }
    let n = input.read(&mut buf[..size])?;
    if n == 0 {
        return Ok(None);
    }
    // A single read may stop mid-line; finish that line so the chunk ends on a
    // row boundary. This blocks only until the current line completes, not for
    // a whole chunk.
    let mut len = n;
    if buf[n - 1] != b'\n' {
        rest.clear();
        input.read_until(b'\n', rest)?;
        len = n + rest.len();
        if buf.len() < len {
            buf.resize(len, 0);
        }
        buf[n..len].copy_from_slice(rest);
    }
    std::str::from_utf8(&buf[..len])
        .map(Some)
        .map_err(|e| Error::Other(format!("input is not valid UTF-8: {e}")))
}

/// Room for [`next_chunk_available`] to read into, kept from chunk to chunk
/// so a read neither allocates nor clears a chunk-sized buffer.
#[derive(Default)]
struct ChunkSpace {
    /// The chunk; only its first bytes hold the latest one.
    buf: Vec<u8>,
    /// The end of a line a read stopped in.
    rest: Vec<u8>,
}

fn read_fully<R: io::Read>(input: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match input.read(&mut buf[total..])? {
            0 => break,
            n => total += n,
        }
    }
    Ok(total)
}

/// Run a compiled plan over a reader (e.g. stdin), writing header and rows to
/// `output`. A seekable file should go through [`run_file`], which can shard.
pub fn run<R: BufRead, W: Write + Send>(
    plan: &Plan,
    out_header: &[String],
    opts: &RunOpts,
    input: &mut R,
    output: &mut W,
) -> Result<(), Error> {
    write_header(output, out_header)?;
    run_body(plan, opts, input, output)
}

/// Dispatch the body of a run over a reader (header already written).
fn run_body<R: BufRead, W: Write + Send>(
    plan: &Plan,
    opts: &RunOpts,
    input: &mut R,
    output: &mut W,
) -> Result<(), Error> {
    // The stages at the front that pass rows on one at a time run as one
    // chain, single-threaded, when one of them must see the rows in order
    // (see `RowChain::preferred`): rows stream out when nothing follows, and
    // a full `head` stops the reading. Stages after the chain see only the
    // rows it let through, so they run over those in memory.
    let (mut chain, rest) = RowChain::front(&plan.stages, opts);
    if chain.preferred() {
        if rest.is_empty() {
            return stream_rows(&mut chain, opts.chunk_size, input, output);
        }
        let mut rows: Vec<OwnedRow> = Vec::new();
        scan(&mut chain, opts.chunk_size, input, &mut rows)?;
        return write_rows(output, &apply_stages_over_rows(rest, rows, opts)?);
    }
    // `stats` reduces the stream to a tiny profile; stream the input through it
    // (O(columns) memory) and run any following stages over that profile.
    if let Some((pre, stats, post)) = stats_shape(plan) {
        return run_stats_streaming(pre, stats, post, opts, input, output);
    }
    // `group … | agg …` reduces the stream to one row per key; fold the input
    // through a `Grouper` (O(groups) memory) and run any following stages over
    // the per-group rows — the per-key sibling of the `stats` path above.
    if let Some((pre, g, post)) = group_shape(plan) {
        return run_group_streaming(pre, g, post, opts, input, output);
    }
    match row_statements(&plan.stages) {
        Some(stmts) if opts.threads > 1 => {
            stream_transform_parallel(stmts, opts.threads, opts.chunk_size, input, output)
        }
        Some(_) => stream_rows(&mut chain, opts.chunk_size, input, output),
        None => run_staged(plan, opts, input, output),
    }
}

/// The statements of a plan whose stages are at most one transform with no
/// stateful statement, which each row passes through on its own, whatever
/// the rows before it: an empty list for a plan with no stages, such as
/// `fmt` alone.
fn row_statements(stages: &[Stage]) -> Option<&[Stmt]> {
    match stages {
        [] => Some(&[]),
        [Stage::Transform(stmts)] if !stmts.iter().any(Stmt::is_stateful) => Some(stmts),
        _ => None,
    }
}

/// A row window: drop the first `skip` rows, then pass the next `limit`.
struct Window {
    skip: usize,
    limit: usize,
    /// Rows offered so far.
    seen: usize,
}

impl Window {
    fn new(skip: usize, limit: usize) -> Self {
        Window {
            skip,
            limit,
            seen: 0,
        }
    }

    /// Offer the next row: `true` if it is inside the window.
    fn admit(&mut self) -> bool {
        let inside = self.seen >= self.skip && !self.done();
        self.seen += 1;
        inside
    }

    /// Whether the window is full, so no later row can be admitted (at once
    /// when the limit is 0, whatever the skip).
    fn done(&self) -> bool {
        self.limit == 0 || self.seen >= self.skip.saturating_add(self.limit)
    }
}

/// A stage that passes rows on one at a time, with what it keeps between
/// rows.
enum RowStep<'p> {
    /// Statements, and their state when one of them is stateful.
    Transform(&'p [Stmt], Option<Stateful>),
    /// `head` or `tail +N`.
    Window(Window),
    /// `uniq`: its key columns, the keys seen so far, and the current row's
    /// key.
    Uniq(&'p [usize], HashSet<String>, String),
    /// An inner or left `join`.
    Join(Box<JoinStep<'p>>),
    /// `select -B N -A M`.
    Context(Box<Context<'p>>),
}

/// Run `row` through `steps`, handing `emit` each row that comes out of the
/// last (a join may make it several).
fn pass_through<'a, F: FnMut(&mut Vec<Field<'a>>)>(
    steps: &mut [RowStep],
    row: &mut Vec<Field<'a>>,
    scratch: &mut Vec<Field<'a>>,
    emit: &mut F,
) -> Result<(), Error> {
    let Some((step, rest)) = steps.split_first_mut() else {
        emit(row);
        return Ok(());
    };
    let kept = match step {
        RowStep::Transform(stmts, None) => apply_stmts(stmts, row, scratch, &EvalCtx::default())?,
        RowStep::Transform(stmts, Some(state)) => state.apply(stmts, row, scratch)?,
        RowStep::Window(window) => window.admit(),
        RowStep::Uniq(positions, seen, key) => {
            uniq_key(key, row, positions);
            first_seen(seen, key)
        }
        RowStep::Join(join) => {
            return join.probe(row, |joined| pass_through(rest, joined, scratch, emit));
        }
        RowStep::Context(context) => context.offer(row, scratch, |held, scratch| {
            let mut held: Vec<Field<'a>> = held;
            pass_through(rest, &mut held, scratch, emit)
        })?,
    };
    if kept {
        pass_through(rest, row, scratch, emit)
    } else {
        Ok(())
    }
}

/// An inner or left join run a row at a time: each left row is probed
/// against the right file's table, built when the first row comes (or by
/// [`RowChain::finish`] when none does).
struct JoinStep<'p> {
    stmt: &'p JoinStmt,
    opts: &'p RunOpts,
    table: Option<JoinTable>,
    /// The current row's key.
    key: String,
}

impl JoinStep<'_> {
    /// Hand `then` each row left row `row` joins into (see
    /// [`JoinTable::join`]).
    fn probe<'a>(
        &mut self,
        row: &[Field<'a>],
        mut then: impl FnMut(&mut Vec<Field<'a>>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let table = match &mut self.table {
            Some(table) => table,
            table @ None => table.insert(JoinTable::build(self.stmt, self.opts)?),
        };
        table.join(self.stmt, row, &mut self.key, |_, mut joined| {
            then(&mut joined)
        })
    }
}

/// What a stage holding a stateful statement (`prev()`/`rownum()`) keeps
/// between rows, which it must see in input order.
struct Stateful {
    /// Rows seen so far.
    rownum: u64,
    /// For the statement at each index, `None` when it is not stateful, else
    /// the positions of the columns its `prev()` reads (none for a statement
    /// that reads only `rownum()`).
    prev_positions: Vec<Option<Vec<usize>>>,
    /// The row before the current one as the statement at each index left it
    /// (see [`Stateful::apply`]). Only the cells its `prev()` reads are kept up
    /// to date.
    prev_rows: Vec<Option<OwnedRow>>,
    /// The current row's saved cells, before they become the previous row.
    /// Swapped with `prev_rows`, so the cells' strings are reused.
    saved: OwnedRow,
}

impl Stateful {
    fn new(stmts: &[Stmt]) -> Stateful {
        Stateful {
            rownum: 0,
            prev_positions: stmts
                .iter()
                .map(|s| s.is_stateful().then(|| s.prev_positions()))
                .collect(),
            prev_rows: vec![None; stmts.len()],
            saved: Vec::new(),
        }
    }

    /// Apply `stmts` to the next row. `prev(C)` resolves C's position against
    /// the header *as that statement sees it* — after any earlier
    /// `cols`/`rename`/`add` in the same stage, but before any later one, or,
    /// for the column an `add` appends, the position the column takes. So the
    /// previous row is kept as each stateful statement left it: the same as it
    /// saw it, except for the cell an `add` wrote, which its own `prev()` then
    /// reads. `prev` thus tracks the previous row that reached that statement
    /// (independent of a later `select`), and `rownum` counts every entering
    /// row, 1-based.
    fn apply<'a>(
        &mut self,
        stmts: &[Stmt],
        row: &mut Vec<Field<'a>>,
        scratch: &mut Vec<Field<'a>>,
    ) -> Result<bool, Error> {
        self.rownum += 1;
        for (k, stmt) in stmts.iter().enumerate() {
            let survived = if let Some(positions) = &self.prev_positions[k] {
                let ctx = EvalCtx {
                    prev_row: self.prev_rows[k].as_deref(),
                    rownum: self.rownum,
                    errors_dropped: false,
                };
                let survived = stmt.apply(row, scratch, &ctx)?;
                save_cells(&mut self.saved, row, positions);
                std::mem::swap(
                    self.prev_rows[k].get_or_insert_with(Vec::new),
                    &mut self.saved,
                );
                survived
            } else {
                stmt.apply(row, scratch, &EvalCtx::default())?
            };
            if !survived {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Copy the cells of `row` at `positions`, sorted, into `saved`, reusing the
/// strings `saved` holds there. A cell past the row's end is saved empty, as
/// `prev()` reads it. The cells at other positions are left as they were.
fn save_cells(saved: &mut OwnedRow, row: &[Field], positions: &[usize]) {
    if let Some(&last) = positions.last()
        && saved.len() <= last
    {
        saved.resize(last + 1, Field::Str(""));
    }
    for &p in positions {
        saved[p].copy_from(row.get(p).unwrap_or(&Field::Str("")));
    }
}

/// What a `select -B N -A M` keeps between rows, which it must see in order:
/// the last rows that did not match (up to `before` of them), and how many
/// more rows to let through after the last match.
struct Context<'p> {
    stmt: &'p ContextStmt,
    /// The select's state when it reads `prev()`/`rownum()`.
    state: Option<Stateful>,
    held: VecDeque<OwnedRow>,
    after_left: usize,
}

impl<'p> Context<'p> {
    fn new(stmt: &'p ContextStmt) -> Self {
        Context {
            stmt,
            state: stmt
                .select
                .is_stateful()
                .then(|| Stateful::new(std::slice::from_ref(&stmt.select))),
            held: VecDeque::new(),
            after_left: 0,
        }
    }

    /// Offer the next row: whether it is let through. A match first hands
    /// `release` the rows held above it, oldest first, with `scratch`; a row
    /// not let through is held in their place, the oldest dropped once
    /// `before` are held.
    fn offer<'a>(
        &mut self,
        row: &mut Vec<Field<'a>>,
        scratch: &mut Vec<Field<'a>>,
        mut release: impl FnMut(OwnedRow, &mut Vec<Field<'a>>) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        let select = std::slice::from_ref(&self.stmt.select);
        let hit = match &mut self.state {
            Some(state) => state.apply(select, row, scratch)?,
            None => apply_stmts(select, row, scratch, &EvalCtx::default())?,
        };
        if hit {
            for held in self.held.drain(..) {
                release(held, scratch)?;
            }
            self.after_left = self.stmt.after;
            return Ok(true);
        }
        if self.after_left > 0 {
            self.after_left -= 1;
            return Ok(true);
        }
        if self.stmt.before > 0 {
            if self.held.len() == self.stmt.before {
                self.held.pop_front();
            }
            self.held.push_back(owned_row(row));
        }
        Ok(false)
    }
}

/// The stages at the front of a plan, or after its single `sort`, that pass
/// rows on one at a time, run together over the input or the sort's merge.
struct RowChain<'p> {
    steps: Vec<RowStep<'p>>,
}

impl<'p> RowChain<'p> {
    /// The chain of the stages at the front of `stages` that pass rows on
    /// one at a time, and the stages after them.
    fn front(stages: &'p [Stage], opts: &'p RunOpts) -> (RowChain<'p>, &'p [Stage]) {
        let mut steps = Vec::new();
        for (i, stage) in stages.iter().enumerate() {
            steps.push(match stage {
                Stage::Transform(stmts) => RowStep::Transform(
                    stmts,
                    stmts
                        .iter()
                        .any(Stmt::is_stateful)
                        .then(|| Stateful::new(stmts)),
                ),
                Stage::Skip(n) => RowStep::Window(Window::new(*n, usize::MAX)),
                Stage::Head(n) => RowStep::Window(Window::new(0, *n)),
                Stage::Uniq(u) => RowStep::Uniq(&u.positions, HashSet::new(), String::new()),
                Stage::Context(c) => RowStep::Context(Box::new(Context::new(c))),
                // Those add the right side's unmatched rows after every left
                // one.
                Stage::Join(j) if j.join_type.keeps_right_unmatched() => {
                    return (RowChain { steps }, &stages[i..]);
                }
                Stage::Join(j) => RowStep::Join(Box::new(JoinStep {
                    stmt: j,
                    opts,
                    table: None,
                    key: String::new(),
                })),
                Stage::Sort(_)
                | Stage::Tail(_)
                | Stage::DropLast(_)
                | Stage::Stats(_)
                | Stage::Group(_) => return (RowChain { steps }, &stages[i..]),
            });
        }
        (RowChain { steps }, &[])
    }

    /// Whether the chain is the way to run its stages: it holds more than
    /// stateless statements (which other paths run in parallel), namely a
    /// step that must see the rows one at a time and in order (a `head` or
    /// `tail +N`, a `uniq`, a stateful statement, a `select -B`/`-A`), or a
    /// join.
    fn preferred(&self) -> bool {
        self.steps.iter().any(|step| match step {
            RowStep::Transform(_, state) => state.is_some(),
            RowStep::Window(_) | RowStep::Uniq(..) | RowStep::Join(_) | RowStep::Context(_) => true,
        })
    }

    /// Whether every step is a window, which does not read the rows.
    fn only_windows(&self) -> bool {
        self.steps.iter().all(|step| match step {
            RowStep::Window(_) => true,
            RowStep::Transform(..) | RowStep::Uniq(..) | RowStep::Join(_) | RowStep::Context(_) => {
                false
            }
        })
    }

    /// Whether a full `head` lets no more rows through.
    fn done(&self) -> bool {
        self.steps
            .iter()
            .any(|s| matches!(s, RowStep::Window(w) if w.done()))
    }

    /// Whether every step leaves a row's cells as they are, so a row that
    /// comes out is its line as read.
    fn keeps_cells(&self) -> bool {
        self.steps.iter().all(|step| match step {
            RowStep::Transform(stmts, _) => stmts_keep_cells(stmts),
            RowStep::Window(_) | RowStep::Uniq(..) => true,
            // A released row is not the line just read.
            RowStep::Join(_) | RowStep::Context(_) => false,
        })
    }

    /// Run `row` through every step, handing `emit` each row that comes out
    /// of the last (a join may make it several).
    fn pass<'a>(
        &mut self,
        row: &mut Vec<Field<'a>>,
        scratch: &mut Vec<Field<'a>>,
        mut emit: impl FnMut(&mut Vec<Field<'a>>),
    ) -> Result<(), Error> {
        pass_through(&mut self.steps, row, scratch, &mut emit)
    }

    /// Build the table of every join no row reached, so an error on its
    /// right side is reported even when no left row comes.
    fn finish(&mut self) -> Result<(), Error> {
        for step in &mut self.steps {
            if let RowStep::Join(join) = step
                && join.table.is_none()
            {
                join.table = Some(JoinTable::build(join.stmt, join.opts)?);
            }
        }
        Ok(())
    }
}

/// Where [`scan`] puts the rows that make it through.
trait RowSink {
    fn row(&mut self, row: &[Field<'_>]);
    /// [`RowSink::row`] for a row whose cells are those of `line`, as read.
    fn unchanged_row(&mut self, row: &[Field<'_>], _line: &str) {
        self.row(row);
    }
    /// [`RowSink::row`] for a row already owned, which a sink may keep.
    #[cfg(feature = "parquet")]
    fn take_row(&mut self, row: OwnedRow) {
        self.row(&row);
    }
    /// The end of a chunk of input.
    fn chunk_end(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

/// Rows written to `output` as CSV lines, flushed after each chunk so a slow
/// stream's rows do not wait for the next one.
struct LinesTo<'w, W> {
    buf: String,
    output: &'w mut W,
}

impl<W: Write> RowSink for LinesTo<'_, W> {
    fn row(&mut self, row: &[Field<'_>]) {
        csv::write_row(&mut self.buf, row);
    }

    fn unchanged_row(&mut self, row: &[Field<'_>], line: &str) {
        csv::write_unchanged(&mut self.buf, line, row);
    }

    fn chunk_end(&mut self) -> Result<(), Error> {
        self.output.write_all(self.buf.as_bytes())?;
        self.output.flush()?;
        self.buf.clear();
        Ok(())
    }
}

impl RowSink for Vec<OwnedRow> {
    fn row(&mut self, row: &[Field<'_>]) {
        self.push(owned_row(row));
    }

    #[cfg(feature = "parquet")]
    fn take_row(&mut self, row: OwnedRow) {
        self.push(row);
    }
}

/// [`scan`] `chain` over `input`, writing the rows that make it through to
/// `output`.
fn stream_rows<R: BufRead, W: Write>(
    chain: &mut RowChain,
    chunk_size: usize,
    input: &mut R,
    output: &mut W,
) -> Result<(), Error> {
    let mut lines = LinesTo {
        buf: String::new(),
        output,
    };
    scan(chain, chunk_size, input, &mut lines)
}

/// Run `input`'s rows through `chain` single-threaded, handing the ones that
/// make it through to `sink`, and stop once the chain is done. Reads only as
/// much input as it needs (via [`next_chunk_available`]) so it stops
/// promptly on a stream rather than blocking for a full chunk.
fn scan<R: BufRead>(
    chain: &mut RowChain,
    chunk_size: usize,
    input: &mut R,
    sink: &mut impl RowSink,
) -> Result<(), Error> {
    let mut space = ChunkSpace::default();
    let keeps_cells = chain.keeps_cells();
    while !chain.done() {
        let Some(chunk) = next_chunk_available(input, chunk_size, &mut space)? else {
            break;
        };
        let mut scratch: Vec<Field> = Vec::new();
        let mut err: Option<Error> = None;
        // A row's line is passed on only when the chain leaves its cells
        // as read.
        if keeps_cells {
            csv::parse_chunk_lines(chunk, |row, line| {
                if err.is_none() && !chain.done() {
                    err = chain
                        .pass(row, &mut scratch, |row| sink.unchanged_row(row, line))
                        .err();
                }
            });
        } else {
            csv::parse_chunk(chunk, |row| {
                if err.is_none() && !chain.done() {
                    err = chain.pass(row, &mut scratch, |row| sink.row(row)).err();
                }
            });
        }
        if let Some(e) = err {
            return Err(e);
        }
        sink.chunk_end()?;
    }
    chain.finish()
}

/// If the plan has exactly one `stats` stage with nothing blocking before it (an
/// optional leading transform only, with no stateful statement), return the
/// pre-stats statements, the stats stage, and the stages that follow it.
/// Anything else (a sort/head before stats, or multiple stats) returns `None`
/// and takes another path.
fn stats_shape(plan: &Plan) -> Option<(&[Stmt], &StatsStmt, &[Stage])> {
    let idxs: Vec<usize> = plan
        .stages
        .iter()
        .enumerate()
        .filter(|(_, s)| matches!(s, Stage::Stats(_)))
        .map(|(i, _)| i)
        .collect();
    let [si] = idxs[..] else { return None };
    let pre = row_statements(&plan.stages[..si])?;
    let Stage::Stats(stats) = &plan.stages[si] else {
        return None;
    };
    Some((pre, stats, &plan.stages[si + 1..]))
}

/// If the plan has exactly one `group` stage with nothing blocking before it
/// (an optional leading transform only, with no stateful statement), return
/// the pre-group statements, the group stage, and the stages that follow it —
/// the `group … | agg …` mirror of [`stats_shape`], enabling the streaming
/// and sharded reduce paths.
fn group_shape(plan: &Plan) -> Option<(&[Stmt], &GroupStmt, &[Stage])> {
    let idxs: Vec<usize> = plan
        .stages
        .iter()
        .enumerate()
        .filter(|(_, s)| matches!(s, Stage::Group(_)))
        .map(|(i, _)| i)
        .collect();
    let [gi] = idxs[..] else { return None };
    let pre = row_statements(&plan.stages[..gi])?;
    let Stage::Group(g) = &plan.stages[gi] else {
        return None;
    };
    Some((pre, g, &plan.stages[gi + 1..]))
}

/// Stream `[pre | stats]`, folding each surviving row into per-column
/// accumulators (O(columns) memory, not O(rows)), then run the post-stats
/// stages over the tiny profile and write it. `stats` must read all input, so it
/// uses the throughput-batched [`next_chunk`].
fn run_stats_streaming<R: BufRead, W: Write>(
    pre: &[Stmt],
    stats: &StatsStmt,
    post: &[Stage],
    opts: &RunOpts,
    input: &mut R,
    output: &mut W,
) -> Result<(), Error> {
    let mut accs: Vec<ColStats> = stats.positions.iter().map(|_| ColStats::new()).collect();
    while let Some(chunk) = next_chunk(input, opts.chunk_size)? {
        let mut scratch: Vec<Field> = Vec::new();
        let mut err: Option<Error> = None;
        csv::parse_chunk(&chunk, |row| {
            if err.is_some() {
                return;
            }
            match apply_stmts(pre, row, &mut scratch, &EvalCtx::default()) {
                Ok(true) => accumulate(&mut accs, &stats.positions, row),
                Ok(false) => {}
                Err(e) => err = Some(e),
            }
        });
        if let Some(e) = err {
            return Err(e);
        }
    }
    let rows = apply_stages_over_rows(post, profile_rows(stats, &accs), opts)?;
    write_rows(output, &rows)
}

/// Stream `[pre | group … | agg …]`, folding each surviving row into a
/// [`Grouper`] (O(groups × aggregated-cols) memory, not O(rows)), then run the
/// post-group stages over the per-group rows and write them. The `group` mirror
/// of [`run_stats_streaming`]; `group` must read all input, so it uses the
/// throughput-batched [`next_chunk`].
fn run_group_streaming<R: BufRead, W: Write>(
    pre: &[Stmt],
    g: &GroupStmt,
    post: &[Stage],
    opts: &RunOpts,
    input: &mut R,
    output: &mut W,
) -> Result<(), Error> {
    let mut grouper = Grouper::new(g);
    while let Some(chunk) = next_chunk(input, opts.chunk_size)? {
        let mut scratch: Vec<Field> = Vec::new();
        let mut err: Option<Error> = None;
        csv::parse_chunk(&chunk, |row| {
            if err.is_some() {
                return;
            }
            match apply_stmts(pre, row, &mut scratch, &EvalCtx::default()) {
                Ok(true) => grouper.update(row),
                Ok(false) => {}
                Err(e) => err = Some(e),
            }
        });
        if let Some(e) = err {
            return Err(e);
        }
    }
    let rows = apply_stages_over_rows(post, grouper.into_rows(), opts)?;
    write_rows(output, &rows)
}

/// Fold one row's profiled cells into the matching accumulators.
#[inline]
fn accumulate(accs: &mut [ColStats], positions: &[usize], row: &[Field]) {
    for (a, &p) in accs.iter_mut().zip(positions) {
        match row.get(p) {
            Some(f) => a.update(f),
            None => a.update(&Field::Str("")),
        }
    }
}

/// Build accumulators over already-materialized rows (the in-memory path).
fn build_colstats(positions: &[usize], rows: &[OwnedRow]) -> Vec<ColStats> {
    let mut accs: Vec<ColStats> = positions.iter().map(|_| ColStats::new()).collect();
    for row in rows {
        accumulate(&mut accs, positions, row);
    }
    accs
}

/// Turn finalized accumulators into the profile rows (one per profiled column).
fn profile_rows(stats: &StatsStmt, accs: &[ColStats]) -> Vec<OwnedRow> {
    stats
        .cols
        .iter()
        .zip(accs)
        .map(|(name, a)| a.to_row(name))
        .collect()
}

/// Per-group state: the key cells (emitted verbatim, in first-seen order), a
/// row counter (for a bare `count`), a [`ColStats`] per *distinct* aggregated
/// column, and the value set per *distinct* `count_distinct` column. One per
/// distinct key — O(groups × aggregated-cols) memory, plus the distinct values.
struct GroupAcc {
    key: OwnedRow,
    rows: u64,
    stats: Vec<ColStats>,
    distinct: Vec<HashSet<String>>,
}

/// Where one aggregate reads a group's state.
#[derive(Clone, Copy)]
enum Slot {
    /// A bare `count`: the row counter.
    Rows,
    /// An index into `GroupAcc::stats`.
    Stats(usize),
    /// An index into `GroupAcc::distinct`.
    Distinct(usize),
}

/// `group … | agg …` reducer. The per-key sibling of [`build_colstats`]:
/// folds rows into per-group accumulators keyed by the CSV-encoded key cells,
/// preserving first-seen order. Aggregates sharing a column share one
/// `ColStats` / value set (deduped by position).
struct Grouper<'a> {
    g: &'a GroupStmt,
    /// Distinct `ColStats` column positions (a bare `count` and
    /// `count_distinct` contribute none).
    stat_positions: Vec<usize>,
    /// Distinct `count_distinct` column positions.
    distinct_positions: Vec<usize>,
    /// For each agg, where it reads a group's state.
    agg_slot: Vec<Slot>,
    index: HashMap<String, usize>,
    groups: Vec<GroupAcc>,
    /// The current row's key cells, CSV-encoded, reused across rows; the cells
    /// are copied into a group only on first sight.
    keybuf: String,
    /// A numeric cell's text for the `count_distinct` sets.
    numbuf: String,
}

impl<'a> Grouper<'a> {
    fn new(g: &'a GroupStmt) -> Self {
        // The slot of `p` in `positions`, appending it on first sight.
        fn slot_of(positions: &mut Vec<usize>, p: usize) -> usize {
            positions.iter().position(|&q| q == p).unwrap_or_else(|| {
                positions.push(p);
                positions.len() - 1
            })
        }
        let mut stat_positions: Vec<usize> = Vec::new();
        let mut distinct_positions: Vec<usize> = Vec::new();
        let agg_slot = g
            .aggs
            .iter()
            .map(|a| match (a.func, a.pos) {
                (_, None) => Slot::Rows,
                (AggFunc::CountDistinct, Some(p)) => {
                    Slot::Distinct(slot_of(&mut distinct_positions, p))
                }
                (_, Some(p)) => Slot::Stats(slot_of(&mut stat_positions, p)),
            })
            .collect();
        Grouper {
            g,
            stat_positions,
            distinct_positions,
            agg_slot,
            index: HashMap::new(),
            groups: Vec::new(),
            keybuf: String::new(),
            numbuf: String::new(),
        }
    }

    fn update(&mut self, row: &[Field]) {
        encode_key(&mut self.keybuf, row, &self.g.key_positions);
        let idx = match self.index.get(&self.keybuf) {
            Some(&i) => i,
            None => {
                let i = self.groups.len();
                // First sight of this key: copy it in, with room for the
                // aggregates, which `into_rows` appends.
                self.index.insert(self.keybuf.clone(), i);
                let mut key = Vec::with_capacity(self.g.key_positions.len() + self.g.aggs.len());
                key.extend(self.g.key_positions.iter().map(|&p| {
                    row.get(p)
                        .map_or(Field::Str(""), |f| f.clone().into_owned())
                }));
                self.groups.push(GroupAcc {
                    key,
                    rows: 0,
                    stats: self
                        .stat_positions
                        .iter()
                        .map(|_| ColStats::new())
                        .collect(),
                    distinct: self
                        .distinct_positions
                        .iter()
                        .map(|_| HashSet::new())
                        .collect(),
                });
                i
            }
        };
        let acc = &mut self.groups[idx];
        acc.rows += 1;
        for (slot, &p) in self.stat_positions.iter().enumerate() {
            match row.get(p) {
                Some(f) => acc.stats[slot].update(f),
                None => acc.stats[slot].update(&Field::Str("")),
            }
        }
        for (slot, &p) in self.distinct_positions.iter().enumerate() {
            // The cell's text, without allocating for a number: the set is
            // probed first, so only a new value is copied in.
            let cell: &str = match row.get(p) {
                Some(Field::Str(s)) => s,
                Some(Field::Owned(s)) => s,
                Some(Field::Num(n)) => {
                    self.numbuf.clear();
                    crate::field::format_num_into(*n, &mut self.numbuf);
                    &self.numbuf
                }
                None => "",
            };
            // Empty cells are skipped, as `count(col)` skips them.
            if !cell.is_empty() && !acc.distinct[slot].contains(cell) {
                acc.distinct[slot].insert(cell.to_string());
            }
        }
    }

    /// Fold another shard's partial `Grouper` into this one, preserving
    /// first-seen order: keys already present accumulate (rows, a per-column
    /// [`ColStats::merge`], a union of the distinct values), keys new to this
    /// accumulator are appended in the other's first-seen order. Both share the
    /// same `GroupStmt`, so the `stats` and `distinct` vectors line up
    /// slot-for-slot. The reduce mirror of [`Self::update`];
    /// merging in file order makes the merged result match a single pass (modulo
    /// the ~1-ULP `sum`/`mean`/`stddev` drift any parallel reduction has, since
    /// the float combine sums in a different order — like sharded `stats`).
    fn merge(&mut self, other: Grouper<'a>) {
        // The other side's encoded keys, by group, taken from its index.
        let mut keys: Vec<String> = vec![String::new(); other.groups.len()];
        for (key, i) in other.index {
            keys[i] = key;
        }
        for (acc, key) in other.groups.into_iter().zip(keys) {
            match self.index.get(&key) {
                Some(&i) => {
                    let dst = &mut self.groups[i];
                    dst.rows += acc.rows;
                    for (d, s) in dst.stats.iter_mut().zip(&acc.stats) {
                        d.merge(s);
                    }
                    for (d, s) in dst.distinct.iter_mut().zip(acc.distinct) {
                        d.extend(s);
                    }
                }
                None => {
                    let i = self.groups.len();
                    self.index.insert(key, i);
                    self.groups.push(acc);
                }
            }
        }
    }

    /// Emit one row per group: key cells followed by one cell per aggregate.
    fn into_rows(self) -> Vec<OwnedRow> {
        let Grouper {
            g,
            agg_slot,
            groups,
            ..
        } = self;
        groups
            .into_iter()
            .map(|mut acc| {
                let mut row = std::mem::take(&mut acc.key);
                for (a, &slot) in g.aggs.iter().zip(&agg_slot) {
                    row.push(agg_value(a.func, slot, &acc));
                }
                row
            })
            .collect()
    }
}

/// One aggregate's output cell. Numeric aggregates over a text/empty column are
/// blank (the same policy `stats` uses).
fn agg_value(func: AggFunc, slot: Slot, acc: &GroupAcc) -> Field<'static> {
    let stats = match slot {
        // Bare `count` counts rows; `count(col)` counts non-empty cells.
        Slot::Rows => return Field::Num(acc.rows as f64),
        Slot::Distinct(i) => return Field::Num(acc.distinct[i].len() as f64),
        Slot::Stats(i) => &acc.stats[i],
    };
    match func {
        AggFunc::Count => Field::Num(stats.count() as f64),
        AggFunc::CountDistinct => unreachable!("count_distinct reads a Distinct slot"),
        AggFunc::Min => stats.min_field(),
        AggFunc::Max => stats.max_field(),
        AggFunc::Sum => num_or_blank(stats, ColStats::sum),
        AggFunc::Mean => num_or_blank(stats, ColStats::mean),
        AggFunc::Stddev => stats.stddev_field(),
    }
}

fn num_or_blank(stats: &ColStats, f: fn(&ColStats) -> f64) -> Field<'static> {
    if stats.has_numeric() {
        Field::Num(f(stats))
    } else {
        Field::Str("")
    }
}

/// Reduce already-materialized rows by `group … | agg …` (the in-memory path).
fn group_rows(g: &GroupStmt, rows: &[OwnedRow]) -> Vec<OwnedRow> {
    let mut grouper = Grouper::new(g);
    for row in rows {
        grouper.update(row);
    }
    grouper.into_rows()
}

/// Read and parse the header of a file, returning the header, the byte offset
/// where the data rows begin, and the file length.
pub fn read_header_from_path(path: &Path) -> Result<(Vec<String>, u64, u64), Error> {
    let file_len = std::fs::metadata(path)?.len();
    let mut reader = BufReader::new(File::open(path)?);
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line)?;
    if line.is_empty() {
        return Err(Error::Other("input is empty (no header line)".into()));
    }
    let data_start = line.len() as u64; // bytes consumed including the newline
    let text = std::str::from_utf8(&line)
        .map_err(|e| Error::Other(format!("header is not valid UTF-8: {e}")))?;
    let text = text.strip_suffix('\n').unwrap_or(text);
    Ok((csv::parse_header(text), data_start, file_len))
}

/// Run a plan over a seekable file. A lone transform stage with `threads > 1`
/// is **sharded**: each worker reads its own byte range, with no central
/// reader. So are `stats` and `agg` (see below). Everything else falls back
/// to the reader-based path. The bytes of `input` consumed are counted into
/// `progress`.
pub fn run_file<W: Write + Send>(
    plan: &Plan,
    out_header: &[String],
    opts: &RunOpts,
    input: InputFile,
    progress: &Progress,
    output: &mut W,
) -> Result<(), Error> {
    write_header(output, out_header)?;

    // A stateful statement must see the rows in order, so it never shards:
    // the reader path runs it (see `run_body`).
    if let Some(stmts) = row_statements(&plan.stages)
        && opts.threads > 1
    {
        return run_sharded(stmts, input, opts.threads, progress, output);
    }

    // Shards of `opts.shard_bytes`: they follow the file, not `-n`, so a sum
    // over them comes out the same at every `-n`.
    let size_shards = input
        .len
        .saturating_sub(input.data_start)
        .div_ceil(opts.shard_bytes.max(1)) as usize;

    // `stats` reduces associatively, so shard it over the file too, even at
    // `-n 1`.
    if let Some((pre, stats, post)) = stats_shape(plan) {
        let merged = run_stats_sharded(pre, &stats.positions, input, opts, size_shards, progress)?;
        let rows = apply_stages_over_rows(post, profile_rows(stats, &merged), opts)?;
        return write_rows(output, &rows);
    }

    // `group … | agg …` reduces per key associatively, so shard it over the
    // file too — the per-key mirror of the `stats` branch above. Each shard
    // costs a partial group per key, so an aggregate that adds floats takes
    // at most `MAX_FLOAT_AGG_SHARDS` of them, and one that does not, where the
    // shards cannot change the result, takes one per worker, or at `-n 1`
    // streams.
    if let Some((pre, g, post)) = group_shape(plan) {
        let adds_floats = g.aggs.iter().any(|a| a.func.adds_floats());
        if opts.threads > 1 || adds_floats {
            let shards = if adds_floats {
                size_shards.min(MAX_FLOAT_AGG_SHARDS)
            } else {
                opts.threads
            };
            let grouper = run_group_sharded(pre, g, input, opts, shards, progress)?;
            let rows = apply_stages_over_rows(post, grouper.into_rows(), opts)?;
            return write_rows(output, &rows);
        }
    }

    let mut file = File::open(input.path)?;
    file.seek(SeekFrom::Start(input.data_start))?;
    let mut reader = BufReader::new(Counted::new(file, progress.clone()));
    run_body(plan, opts, &mut reader, output)
}

/// Run a plan over a `.parquet` file (feature `parquet`). Batches decode to
/// owned, typed rows (numeric columns are already `Field::Num`, so no cast is
/// needed). A pure transform streams batch by batch (O(batch) memory), and
/// with `-n>1` shards across row groups. Anything else runs the stages at the
/// front that pass rows on one at a time as batches decode, stopping once a
/// full `head` among them lets no more rows through, and the rest over the
/// rows they kept.
#[cfg(feature = "parquet")]
pub fn run_parquet<W: Write + Send>(
    plan: &Plan,
    out_header: &[String],
    opts: &RunOpts,
    path: &Path,
    progress: &Progress,
    output: &mut W,
) -> Result<(), Error> {
    write_header(output, out_header)?;

    // A lone transform with no stateful statement, or no stage, is
    // order-independent: stream it, sharded across row groups when `-n>1`
    // (the parquet mirror of `run_sharded`).
    if let Some(stmts) = row_statements(&plan.stages) {
        if opts.threads > 1 {
            return run_parquet_sharded(stmts, opts.threads, path, progress, output);
        }
        let mut reader = crate::parquet::ParquetReader::open(path, progress)?;
        let mut out_buf = String::new();
        let mut scratch: Vec<Field> = Vec::new();
        while let Some(batch) = reader.next_batch() {
            out_buf.clear();
            for mut row in batch? {
                if apply_stmts(stmts, &mut row, &mut scratch, &EvalCtx::default())? {
                    csv::write_row(&mut out_buf, &row);
                }
            }
            output.write_all(out_buf.as_bytes())?;
        }
        return Ok(());
    }

    // Otherwise the stages at the front that pass rows on one at a time run
    // as the batches decode, so a full `head` among them stops the decoding;
    // their rows stream out when nothing follows, else the rest runs over
    // them in memory.
    let mut reader = crate::parquet::ParquetReader::open(path, progress)?;
    let (mut chain, rest) = RowChain::front(&plan.stages, opts);
    if rest.is_empty() {
        let mut lines = LinesTo {
            buf: String::new(),
            output,
        };
        return decode_through(&mut chain, &mut reader, &mut lines);
    }
    let mut rows: Vec<OwnedRow> = Vec::new();
    decode_through(&mut chain, &mut reader, &mut rows)?;
    write_rows(output, &apply_stages_over_rows(rest, rows, opts)?)
}

/// Decode `reader`'s batches through `chain` into `sink`, a batch a chunk,
/// until the chain is done.
#[cfg(feature = "parquet")]
fn decode_through(
    chain: &mut RowChain,
    reader: &mut crate::parquet::ParquetReader,
    sink: &mut impl RowSink,
) -> Result<(), Error> {
    let mut scratch: Vec<Field> = Vec::new();
    while !chain.done()
        && let Some(batch) = reader.next_batch()
    {
        for mut row in batch? {
            if chain.done() {
                break;
            }
            chain.pass(&mut row, &mut scratch, |row| {
                sink.take_row(std::mem::take(row));
            })?;
        }
        sink.chunk_end()?;
    }
    chain.finish()
}

/// Sharded parquet transform: partition the file's row groups into contiguous
/// per-worker blocks, decode + apply each block in parallel, and concatenate the
/// serialized output in row-group (file) order. The parquet mirror of
/// [`run_sharded`]; a file with a single row group can't shard (one worker).
#[cfg(feature = "parquet")]
fn run_parquet_sharded<W: Write>(
    stmts: &[Stmt],
    threads: usize,
    path: &Path,
    progress: &Progress,
    output: &mut W,
) -> Result<(), Error> {
    let n = crate::parquet::num_row_groups(path)?;
    if n == 0 {
        return Ok(()); // header already written; no data rows
    }
    let blocks = partition_row_groups(n, threads);
    let results: Vec<Result<String, Error>> = thread::scope(|scope| {
        let handles: Vec<_> = blocks
            .into_iter()
            .map(|rgs| scope.spawn(move || process_row_groups(stmts, path, rgs, progress)))
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(Error::Other("parquet shard worker panicked".into())))
            })
            .collect()
    });
    for r in results {
        output.write_all(r?.as_bytes())?;
    }
    Ok(())
}

/// Decode one worker's row groups, apply the statements, return serialized rows.
#[cfg(feature = "parquet")]
fn process_row_groups(
    stmts: &[Stmt],
    path: &Path,
    rgs: Vec<usize>,
    progress: &Progress,
) -> Result<String, Error> {
    let mut reader = crate::parquet::ParquetReader::open_row_groups(path, rgs, progress)?;
    let mut out = String::new();
    let mut scratch: Vec<Field> = Vec::new();
    while let Some(batch) = reader.next_batch() {
        for mut row in batch? {
            if apply_stmts(stmts, &mut row, &mut scratch, &EvalCtx::default())? {
                csv::write_row(&mut out, &row);
            }
        }
    }
    Ok(out)
}

/// Split `n` row groups into at most `threads` contiguous blocks, so the workers'
/// outputs concatenate in file order.
#[cfg(feature = "parquet")]
fn partition_row_groups(n: usize, threads: usize) -> Vec<Vec<usize>> {
    let k = threads.min(n).max(1);
    let (base, rem) = (n / k, n % k);
    let mut blocks = Vec::with_capacity(k);
    let mut start = 0;
    for i in 0..k {
        // The first `rem` blocks take one extra group, so all `n` are covered.
        let len = base + usize::from(i < rem);
        blocks.push((start..start + len).collect());
        start += len;
    }
    blocks
}

/// `header`, then the rows `input` holds (about `size` bytes, when known) as
/// they are, ending in a line break as a run's rows do: what a plan with no
/// stage passes on, for a renderer that reads the rows back as CSV and so
/// sees the cells a run would have written. Rows that are not UTF-8 fail with
/// the error a run gives, the place of the bad bytes counted from the start of
/// the rows.
pub fn copy_rows<R: Read>(
    input: &mut R,
    size: Option<u64>,
    header: &[String],
) -> Result<String, Error> {
    let mut head = String::new();
    let header: Vec<Field> = header.iter().map(|s| Field::Str(s.as_str())).collect();
    csv::write_row(&mut head, &header);
    let mut text = Vec::with_capacity(head.len() + size.map_or(0, |n| n as usize) + 1);
    text.extend_from_slice(head.as_bytes());
    input.read_to_end(&mut text)?;
    let mut text = String::from_utf8(text).map_err(|e| {
        // Where the bad bytes are, from the start of the rows.
        let rows = std::str::from_utf8(&e.as_bytes()[head.len()..]);
        let e = rows.expect_err("the header is UTF-8");
        Error::Other(format!("input is not valid UTF-8: {e}"))
    })?;
    if text.len() > head.len() && !text.ends_with('\n') {
        text.push('\n');
    }
    Ok(text)
}

fn write_header<W: Write>(output: &mut W, header: &[String]) -> Result<(), Error> {
    let row: Vec<Field> = header.iter().map(|s| Field::Str(s.as_str())).collect();
    let mut buf = String::new();
    csv::write_row(&mut buf, &row);
    output.write_all(buf.as_bytes())?;
    Ok(())
}

/// Parallel transform: the calling thread reads chunks and tags them with a
/// sequence id, `threads` workers parse + apply + serialize, and a writer
/// thread reassembles output in id order. Each worker owns its chunk, so the
/// borrowed rows never cross a thread boundary.
fn stream_transform_parallel<R: BufRead, W: Write + Send>(
    stmts: &[Stmt],
    threads: usize,
    chunk_size: usize,
    input: &mut R,
    output: &mut W,
) -> Result<(), Error> {
    let cap = threads * 2 + 1;
    let (chunk_tx, chunk_rx) = bounded::<(u64, String)>(cap);
    let (out_tx, out_rx) = bounded::<(u64, Result<String, Error>)>(cap);
    let keeps_cells = stmts_keep_cells(stmts);

    thread::scope(|scope| {
        for _ in 0..threads {
            let chunk_rx = chunk_rx.clone();
            let out_tx = out_tx.clone();
            scope.spawn(move || {
                while let Ok((id, chunk)) = chunk_rx.recv() {
                    let mut out_buf = String::new();
                    let mut scratch: Vec<Field> = Vec::new();
                    let mut err: Option<Error> = None;
                    csv::parse_chunk_lines(&chunk, |row, line| {
                        if err.is_some() {
                            return;
                        }
                        match apply_stmts(stmts, row, &mut scratch, &EvalCtx::default()) {
                            Ok(true) if keeps_cells => {
                                csv::write_unchanged(&mut out_buf, line, row)
                            }
                            Ok(true) => csv::write_row(&mut out_buf, row),
                            Ok(false) => {}
                            Err(e) => err = Some(e),
                        }
                    });
                    let stop = err.is_some();
                    let msg = err.map_or(Ok(out_buf), Err);
                    if out_tx.send((id, msg)).is_err() || stop {
                        break;
                    }
                }
            });
        }
        // Drop the spare handles so the channels close once the spawned
        // workers (and the reader below) are done.
        drop(chunk_rx);
        drop(out_tx);

        // The results are taken in chunk order, so the first error met is the
        // earliest chunk's, which holds the first bad row, whatever order the
        // workers finish in. Returning on it closes `out_rx`, so a worker stops
        // when it next has a result to send.
        let writer = scope.spawn(move || -> Result<(), Error> {
            let mut next = 0u64;
            let mut pending: HashMap<u64, Result<String, Error>> = HashMap::new();
            while let Ok((id, res)) = out_rx.recv() {
                pending.insert(id, res);
                let start = next;
                let mut failed = None;
                while let Some(res) = pending.remove(&next) {
                    match res {
                        Ok(buf) => output.write_all(buf.as_bytes())?,
                        Err(e) => {
                            failed = Some(e);
                            break;
                        }
                    }
                    next += 1;
                }
                // Flush once the in-order prefix advanced, so a live stream
                // sees output without waiting for the BufWriter, and before
                // the first error ends the run.
                if next != start {
                    output.flush()?;
                }
                if let Some(e) = failed {
                    return Err(e);
                }
            }
            Ok(())
        });

        // Reader: feed chunks as input arrives (a single read each, not a full
        // buffer) until input is exhausted or errors, so the workers and writer
        // make progress on a live stream instead of waiting for a 1 MB fill.
        let mut id = 0u64;
        let mut read_err = None;
        let mut space = ChunkSpace::default();
        // The writer returns early only on an error: read no more then.
        while !writer.is_finished() {
            match next_chunk_available(input, chunk_size, &mut space) {
                Ok(Some(chunk)) => {
                    if chunk_tx.send((id, chunk.to_owned())).is_err() {
                        break;
                    }
                    id += 1;
                }
                Ok(None) => break,
                Err(e) => {
                    read_err = Some(e);
                    break;
                }
            }
        }
        drop(chunk_tx);

        // The writer's error, from a bad row in a chunk read before any read
        // error or from writing the output, comes first.
        writer.join().expect("writer thread panicked")?;
        read_err.map_or(Ok(()), Err)
    })
}

/// Sharded transform: split the file's data region into `threads` line-aligned
/// byte ranges and process each on its own thread (no central reader).
/// Shard outputs are written in file order, preserving row order.
fn run_sharded<W: Write>(
    stmts: &[Stmt],
    input: InputFile,
    threads: usize,
    progress: &Progress,
    output: &mut W,
) -> Result<(), Error> {
    let path = input.path;
    over_shards(
        input,
        threads,
        threads,
        |start, end| process_range(stmts, path, start, end, progress),
        |out| Ok(output.write_all(out.as_bytes())?),
    )
}

/// Divide `input`'s data into up to `n` contiguous ranges, each starting and
/// ending on a line boundary, so every row falls in exactly one shard. Empty
/// ranges (more threads than lines) are dropped.
fn shard_ranges(input: InputFile, n: usize) -> Result<Vec<(u64, u64)>, Error> {
    let InputFile {
        path,
        data_start,
        len: file_len,
    } = input;
    if data_start >= file_len {
        return Ok(Vec::new());
    }
    let mut file = File::open(path)?;
    let total = file_len - data_start;
    let mut bounds = Vec::with_capacity(n + 1);
    bounds.push(data_start);
    for i in 1..n {
        let nominal = data_start + total * i as u64 / n as u64;
        bounds.push(snap_to_newline(&mut file, nominal, file_len)?);
    }
    bounds.push(file_len);

    let mut ranges = Vec::with_capacity(n);
    for w in bounds.windows(2) {
        if w[0] < w[1] {
            ranges.push((w[0], w[1]));
        }
    }
    Ok(ranges)
}

/// The byte offset of the start of the line following `pos` (i.e. just past the
/// next `\n` at or after `pos`). Returns `file_len` if no newline follows.
fn snap_to_newline(file: &mut File, pos: u64, file_len: u64) -> Result<u64, Error> {
    if pos >= file_len {
        return Ok(file_len);
    }
    file.seek(SeekFrom::Start(pos))?;
    let mut buf = [0u8; 64 * 1024];
    let mut scanned = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(file_len);
        }
        if let Some(rel) = memchr(b'\n', &buf[..n]) {
            return Ok(pos + scanned + rel as u64 + 1);
        }
        scanned += n as u64;
    }
}

/// How much of a shard's range is read and parsed at a time, and counted
/// into the run's [`Progress`] once parsed.
const PROGRESS_PIECE: usize = 4 << 20;

/// Read one shard's byte range, parse it, apply the statements, and return the
/// serialized survivors.
fn process_range(
    stmts: &[Stmt],
    path: &Path,
    start: u64,
    end: u64,
    progress: &Progress,
) -> Result<String, Error> {
    let mut out = String::new();
    // A row is written as its line only when no statement changes its
    // cells.
    if stmts_keep_cells(stmts) {
        parse_range(path, start, end, progress, |row, line, scratch| {
            if apply_stmts(stmts, row, scratch, &EvalCtx::default())? {
                csv::write_unchanged(&mut out, line, row);
            }
            Ok(())
        })?;
    } else {
        parse_range(path, start, end, progress, |row, _, scratch| {
            if apply_stmts(stmts, row, scratch, &EvalCtx::default())? {
                csv::write_row(&mut out, row);
            }
            Ok(())
        })?;
    }
    Ok(out)
}

/// Parse bytes `start..end` of `path` a piece of about [`PROGRESS_PIECE`] at a
/// time, read into one buffer, handing `on_row` each row, its line and a
/// scratch row for the statements, and counting each piece into `progress` once
/// its rows are done. The range starts and ends on a line boundary. The first
/// error `on_row` returns stops the reading.
fn parse_range(
    path: &Path,
    start: u64,
    end: u64,
    progress: &Progress,
    mut on_row: impl for<'r> FnMut(
        &mut Vec<Field<'r>>,
        &'r str,
        &mut Vec<Field<'r>>,
    ) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::new(file.take(end - start));
    let mut buf = Vec::new();
    loop {
        buf.clear();
        (&mut reader)
            .take(PROGRESS_PIECE as u64)
            .read_to_end(&mut buf)?;
        if buf.is_empty() {
            return Ok(());
        }
        if buf.len() == PROGRESS_PIECE {
            reader.read_until(b'\n', &mut buf)?;
        }
        let piece = std::str::from_utf8(&buf)
            .map_err(|e| Error::Other(format!("input is not valid UTF-8: {e}")))?;
        let mut scratch = Vec::new();
        let mut err = None;
        csv::parse_chunk_lines(piece, |row, line| {
            if err.is_none() {
                err = on_row(row, line, &mut scratch).err();
            }
        });
        if let Some(e) = err {
            return Err(e);
        }
        progress.add(piece.len() as u64);
    }
}

/// Accumulate partial per-column [`ColStats`] over one shard's byte range,
/// applying the pre-stats statements. The partials merge associatively, so the
/// profile is identical regardless of how the file was split.
fn stats_over_range(
    pre: &[Stmt],
    positions: &[usize],
    path: &Path,
    start: u64,
    end: u64,
    progress: &Progress,
) -> Result<Vec<ColStats>, Error> {
    let mut accs: Vec<ColStats> = positions.iter().map(|_| ColStats::new()).collect();
    parse_range(path, start, end, progress, |row, _, scratch| {
        if apply_stmts(pre, row, scratch, &EvalCtx::default())? {
            accumulate(&mut accs, positions, row);
        }
        Ok(())
    })?;
    Ok(accs)
}

/// Run `work` over `input` cut into `shards` line-aligned ranges, on up to
/// `threads` workers, handing each result to `fold` in file order. Worker `k`
/// takes shards `k`, `k + workers`, … and waits with each result until
/// `fold` takes it, so a worker holds one result at a time, and the others
/// read on while `fold` runs. The first error, in file order, stops the run;
/// so does a panic in `work`, as an error where panics unwind (the release
/// build aborts on one).
fn over_shards<T: Send>(
    input: InputFile,
    threads: usize,
    shards: usize,
    work: impl Fn(u64, u64) -> Result<T, Error> + Sync,
    mut fold: impl FnMut(T) -> Result<(), Error>,
) -> Result<(), Error> {
    let ranges = shard_ranges(input, shards.max(1))?;
    let workers = threads.clamp(1, ranges.len().max(1));
    let panicked = || Error::Other("shard worker panicked".into());
    thread::scope(|scope| {
        let results: Vec<_> = (0..workers)
            .map(|k| {
                let (done_tx, done_rx) = bounded(0);
                let (ranges, work) = (&ranges, &work);
                scope.spawn(move || {
                    for &(start, end) in ranges.iter().skip(k).step_by(workers) {
                        let part = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            work(start, end)
                        }))
                        .unwrap_or_else(|_| Err(panicked()));
                        // Closed once `fold` stopped: stop too.
                        if done_tx.send(part).is_err() {
                            return;
                        }
                    }
                });
                done_rx
            })
            .collect();
        for i in 0..ranges.len() {
            fold(results[i % workers].recv().map_err(|_| panicked())??)?;
        }
        Ok(())
    })
}

/// Sharded `stats` over a seekable file: each shard computes partial `ColStats`
/// over its line-aligned byte range, then the partials merge in file order.
/// Returns the merged per-column accumulators; the caller renders the profile
/// and runs any post-stats stages. The reduce mirror of [`run_sharded`].
///
/// The shards depend on the file alone ([`over_shards`]), so the result is
/// the same at any `-n`. Counts, `min` and `max` also match one pass over the
/// rows; floating `sum`/`mean`/`stddev` may differ from one pass (stdin's) in
/// their last digits, as the partials add up in a different order.
fn run_stats_sharded(
    pre: &[Stmt],
    positions: &[usize],
    input: InputFile,
    opts: &RunOpts,
    shards: usize,
    progress: &Progress,
) -> Result<Vec<ColStats>, Error> {
    let path = input.path;
    // Merged into the first shard's, so one shard is exactly one pass.
    let mut merged: Option<Vec<ColStats>> = None;
    over_shards(
        input,
        opts.threads,
        shards,
        |start, end| stats_over_range(pre, positions, path, start, end, progress),
        |part| {
            match &mut merged {
                Some(merged) => {
                    for (m, p) in merged.iter_mut().zip(&part) {
                        m.merge(p);
                    }
                }
                None => merged = Some(part),
            }
            Ok(())
        },
    )?;
    Ok(merged.unwrap_or_else(|| positions.iter().map(|_| ColStats::new()).collect()))
}

/// Accumulate a partial [`Grouper`] over one shard's byte range, applying the
/// pre-group statements. The partials merge associatively ([`Grouper::merge`]),
/// so the grouped output matches a single pass regardless of how the file was
/// split (modulo the ~1-ULP float drift). The `group` mirror of
/// [`stats_over_range`].
fn group_over_range<'a>(
    pre: &[Stmt],
    g: &'a GroupStmt,
    path: &Path,
    start: u64,
    end: u64,
    progress: &Progress,
) -> Result<Grouper<'a>, Error> {
    let mut grouper = Grouper::new(g);
    parse_range(path, start, end, progress, |row, _, scratch| {
        if apply_stmts(pre, row, scratch, &EvalCtx::default())? {
            grouper.update(row);
        }
        Ok(())
    })?;
    Ok(grouper)
}

/// Sharded `group … | agg …` over a seekable file: each shard builds a partial
/// [`Grouper`] over its line-aligned byte range, then the partials merge in file
/// order (preserving first-seen group order). Returns the merged `Grouper`; the
/// caller emits its rows and runs any post-group stages. The reduce mirror of
/// [`run_sharded`], like [`run_stats_sharded`], and the same at any `-n`.
fn run_group_sharded<'a>(
    pre: &[Stmt],
    g: &'a GroupStmt,
    input: InputFile,
    opts: &RunOpts,
    shards: usize,
    progress: &Progress,
) -> Result<Grouper<'a>, Error> {
    let path = input.path;
    let mut merged: Option<Grouper> = None;
    over_shards(
        input,
        opts.threads,
        shards,
        |start, end| group_over_range(pre, g, path, start, end, progress),
        |part| {
            match &mut merged {
                Some(merged) => merged.merge(part),
                None => merged = Some(part),
            }
            Ok(())
        },
    )?;
    Ok(merged.unwrap_or_else(|| Grouper::new(g)))
}

/// Run a plan that contains a `sort`. The common case — exactly one sort —
/// streams input through the pre-sort transforms into an [`ExternalSorter`]
/// (which spills to temp files when large), then streams the merged output
/// through the post-sort transforms. Plans with more than one sort fall back to
/// the simpler in-memory path.
fn run_staged<R: BufRead, W: Write>(
    plan: &Plan,
    opts: &RunOpts,
    input: &mut R,
    output: &mut W,
) -> Result<(), Error> {
    // The external sort handles `[Transform?, Sort, …]` where the stages
    // after the sort pass rows on one at a time: they run as a chain over
    // the merge output. Anything else materializes and runs stage by stage.
    let (pre, rest) = match plan.stages.as_slice() {
        [Stage::Transform(p), rest @ ..] => (p.as_slice(), rest),
        rest => (&[][..], rest),
    };
    let [Stage::Sort(sort), tail @ ..] = rest else {
        return run_staged_in_memory(plan, opts, input, output);
    };
    let (mut chain, after) = RowChain::front(tail, opts);
    if !after.is_empty() {
        return run_staged_in_memory(plan, opts, input, output);
    }

    // Feed raw input blocks to the sorter; its workers parse, apply the
    // pre-sort statements, and sort each block in parallel. When all that
    // follows the sort is windows, which do not read the rows, the workers
    // serialize the output line itself; otherwise typed cells, so a number
    // reaches the stages after the sort with its full value.
    let format = if chain.only_windows() {
        LineFormat::Csv
    } else {
        LineFormat::Typed
    };
    let mut sorter = Sorter::new(
        sort,
        pre,
        format,
        opts.threads,
        opts.temp_dir.clone(),
        opts.sort_buffer,
    );
    let block_size = sorter.block_size();
    while let Some(block) = next_chunk(input, block_size)? {
        sorter.push_block(block);
    }

    // The merge hands us the workers' serialized rows, which run through
    // the chain: output lines go straight out; typed ones are decoded, and
    // serialized again as they come out. A full window stops the merge.
    let mut out_buf: Vec<u8> = Vec::new();
    let mut row_buf = String::new();
    sorter.finish()?.for_each_line(|line| {
        match format {
            LineFormat::Csv => {
                chain.pass(&mut Vec::new(), &mut Vec::new(), |_| {
                    out_buf.extend_from_slice(line);
                })?;
            }
            LineFormat::Typed => {
                let mut row = sort::decode_row(line)?;
                // The row borrows the line, so its scratch lives as long.
                let mut line_scratch = Vec::new();
                chain.pass(&mut row, &mut line_scratch, |row| {
                    row_buf.clear();
                    csv::write_row(&mut row_buf, row);
                    out_buf.extend_from_slice(row_buf.as_bytes());
                })?;
            }
        }
        if out_buf.len() >= 1 << 16 {
            output.write_all(&out_buf)?;
            out_buf.clear();
        }
        Ok(if chain.done() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        })
    })?;
    chain.finish()?;
    output.write_all(&out_buf)?;
    Ok(())
}

/// Materialize all rows, run each stage in turn, then serialize. The fallback
/// for plans with more than one `sort`.
fn run_staged_in_memory<R: BufRead, W: Write>(
    plan: &Plan,
    opts: &RunOpts,
    input: &mut R,
    output: &mut W,
) -> Result<(), Error> {
    let rows = materialize(opts.chunk_size, input)?;
    let rows = apply_stages_over_rows(&plan.stages, rows, opts)?;
    write_rows(output, &rows)
}

/// Run a sequence of stages over already-materialized rows, returning the final
/// rows. The in-memory fallback uses it for the whole plan; the streaming stats
/// path uses it for the (tiny) post-stats stages.
fn apply_stages_over_rows(
    stages: &[Stage],
    mut rows: Vec<OwnedRow>,
    opts: &RunOpts,
) -> Result<Vec<OwnedRow>, Error> {
    for stage in stages {
        match stage {
            Stage::Transform(stmts) => {
                let mut kept = Vec::with_capacity(rows.len());
                let mut scratch: Vec<Field> = Vec::new();
                if stmts.iter().any(Stmt::is_stateful) {
                    let mut state = Stateful::new(stmts);
                    for mut row in rows.drain(..) {
                        if state.apply(stmts, &mut row, &mut scratch)? {
                            kept.push(row);
                        }
                    }
                } else {
                    for mut row in rows.drain(..) {
                        if apply_stmts(stmts, &mut row, &mut scratch, &EvalCtx::default())? {
                            kept.push(row);
                        }
                    }
                }
                rows = kept;
            }
            Stage::Sort(sort) => sort_rows(sort, &mut rows)?,
            Stage::Head(n) => rows.truncate(*n),
            Stage::Tail(n) => {
                let drop = rows.len().saturating_sub(*n);
                rows.drain(..drop);
            }
            Stage::DropLast(n) => rows.truncate(rows.len().saturating_sub(*n)),
            Stage::Skip(n) => {
                rows.drain(..(*n).min(rows.len()));
            }
            Stage::Uniq(u) => dedup_rows(&mut rows, &u.positions),
            Stage::Context(c) => {
                let mut context = Context::new(c);
                let mut kept = Vec::new();
                let mut scratch: Vec<Field> = Vec::new();
                for mut row in rows.drain(..) {
                    let through = context.offer(&mut row, &mut scratch, |held, _| {
                        kept.push(held);
                        Ok(())
                    })?;
                    if through {
                        kept.push(row);
                    }
                }
                rows = kept;
            }
            Stage::Stats(s) => {
                let accs = build_colstats(&s.positions, &rows);
                rows = profile_rows(s, &accs);
            }
            Stage::Group(g) => rows = group_rows(g, &rows),
            Stage::Join(j) => rows = join_rows(j, rows, opts)?,
        }
    }
    Ok(rows)
}

/// Expand each `join`'s file pattern ([`expand_joins`]), then read each
/// right-side file header and resolve its sub-plan, recording
/// the right output header on the `JoinStmt`. Must run before [`Plan::resolve`]
/// (which needs the right header) — it's separate because it does IO. Recurses
/// so a join nested inside a right sub-pipeline is prepared too.
pub fn prepare_joins(plan: &mut Plan) -> Result<(), Error> {
    expand_joins(plan, None, &mut pattern::RealFs)?;
    read_join_headers(plan, &|path| Ok(read_header_from_path(path)?.0))
}

/// Read each join's right file header with `header_of`, given the file's
/// path, and resolve its sub-plan.
pub(crate) fn read_join_headers(
    plan: &mut Plan,
    header_of: &dyn Fn(&Path) -> Result<Vec<String>, Error>,
) -> Result<(), Error> {
    for stage in &mut plan.stages {
        if let Stage::Join(j) = stage {
            read_join_headers(&mut j.right_plan, header_of)?;
            let in_header = header_of(Path::new(&j.file))?;
            j.right_header = j.right_plan.resolve(&in_header)?;
        }
    }
    Ok(())
}

/// The input a `from` names: its first file, and whether more files are
/// joined onto it.
#[derive(Debug)]
pub struct FromInput {
    pub path: String,
    pub several: bool,
}

/// Turn the plan's `from` into its input: expand its items, put the first
/// file's sub-pipeline (then, when it has a part, a suffix on its non-key
/// columns) at the front of the plan, and join every other file after
/// them. Returns the first file; `None` when there is no `from`.
pub fn prepare_from(
    plan: &mut Plan,
    base: Option<&Path>,
    fs: &mut dyn pattern::Fs,
) -> Result<Option<FromInput>, Error> {
    let Some(from) = plan.from.take() else {
        return Ok(None);
    };
    let written = std::mem::take(&mut plan.sources.from);
    let mut files: Vec<JoinStmt> = Vec::new();
    for item in from.items {
        files.extend(expand_item(item, base, fs).map_err(|e| written.place_whole(e))?);
    }
    let mut files = files.into_iter();
    let first = files.next().expect("from has an item");
    let others: Vec<JoinStmt> = files.collect();
    // The parser gives every item keys, or none.
    if !others.is_empty() && first.keys.is_empty() {
        return Err(written.place_whole(Error::Other(
            "from joins several files: give `on KEYS`".into(),
        )));
    }
    let sub = *first.right_plan;
    let mut stages = sub.stages;
    let mut sources = sub.sources.stages;
    sources.resize_with(stages.len(), || vec![written.clone()]);
    // The first file's part, and a check of its keys: nothing else reads
    // them, so a file after a shared `on` read as a key would be lost.
    if first.part.is_some() || !first.keys.is_empty() {
        let keys = first.keys.iter().map(|(l, _)| l.clone()).collect();
        stages.push(Stage::Transform(vec![Stmt::Suffix(SuffixStmt {
            suffix: first
                .part
                .as_ref()
                .map(|p| format!("_{p}"))
                .unwrap_or_default(),
            keys,
            own_keys: first.own_keys,
        })]));
        sources.push(vec![written.clone()]);
    }
    let several = !others.is_empty();
    for j in others {
        stages.push(Stage::Join(j));
        sources.push(vec![written.clone()]);
    }
    plan.stages.splice(0..0, stages);
    plan.sources.stages.splice(0..0, sources);
    merge_transforms(plan);
    Ok(Some(FromInput {
        path: first.file,
        several,
    }))
}

/// Merge each run of adjacent transform stages into one, as the parser
/// would have built them, so `from`'s front stages and the script's first
/// ones run as a single transform (and keep its fast paths).
fn merge_transforms(plan: &mut Plan) {
    let mut i = 1;
    while i < plan.stages.len() {
        if let (Stage::Transform(_), Stage::Transform(_)) = (&plan.stages[i - 1], &plan.stages[i]) {
            let Stage::Transform(next) = plan.stages.remove(i) else {
                unreachable!("matched a transform above")
            };
            let Stage::Transform(prev) = &mut plan.stages[i - 1] else {
                unreachable!("matched a transform above")
            };
            prev.extend(next);
            if i < plan.sources.stages.len() {
                let next = plan.sources.stages.remove(i);
                plan.sources.stages[i - 1].extend(next);
            }
        } else {
            i += 1;
        }
    }
}

/// Expand each join's file pattern into one join per file, in place, its
/// sub-pipeline's joins too; every copy keeps the item's place in the
/// script, and its file's part. `base` is the directory a
/// relative path is read from (`None`: the process's own).
pub fn expand_joins(
    plan: &mut Plan,
    base: Option<&Path>,
    fs: &mut dyn pattern::Fs,
) -> Result<(), Error> {
    let stages = std::mem::take(&mut plan.stages);
    let mut sources = std::mem::take(&mut plan.sources.stages).into_iter();
    for stage in stages {
        let written = sources.next();
        let Stage::Join(mut j) = stage else {
            plan.stages.push(stage);
            plan.sources.stages.extend(written);
            continue;
        };
        expand_joins(&mut j.right_plan, base, fs)?;
        let place = |e: Error| match written.as_ref().and_then(|w| w.first()) {
            Some(w) => w.place_whole(e),
            None => e,
        };
        for copy in expand_item(j, base, fs).map_err(place)? {
            plan.stages.push(Stage::Join(copy));
            plan.sources.stages.extend(written.clone());
        }
    }
    Ok(())
}

/// The joins `j` stands for: itself, or, when its file is a pattern, one
/// per file the pattern matches, with that file's part.
fn expand_item(
    j: JoinStmt,
    base: Option<&Path>,
    fs: &mut dyn pattern::Fs,
) -> Result<Vec<JoinStmt>, Error> {
    if !j.pattern {
        return Ok(vec![j]);
    }
    Ok(pattern::expand(&j.file, base, fs)?
        .into_iter()
        .map(|f| JoinStmt {
            file: f.path,
            pattern: false,
            part: f.part,
            ..j.clone()
        })
        .collect())
}

/// Run a join's right sub-plan over its file and collect the result as owned
/// rows (the build side). The sub-plan is run into a buffer via the normal
/// executor, then its body re-parsed — join is blocking and the right side is
/// the smaller one, so the extra serialize/parse is cheap and reuses all paths.
fn materialize_join_right(j: &JoinStmt, opts: &RunOpts) -> Result<Vec<OwnedRow>, Error> {
    let path = Path::new(&j.file);
    let (_, data_start, file_len) = read_header_from_path(path)?;
    let mut buf: Vec<u8> = Vec::new();
    let right = InputFile {
        path,
        data_start,
        len: file_len,
    };
    // The progress is of the main input, so the right file is not counted.
    run_file(
        &j.right_plan,
        &j.right_header,
        opts,
        right,
        &Progress::default(),
        &mut buf,
    )?;
    // Drop the header line the executor wrote; parse the rest into owned rows.
    let body = memchr(b'\n', &buf).map_or(buf.len(), |i| i + 1);
    let text = std::str::from_utf8(&buf[body..])
        .map_err(|e| Error::Other(format!("join right side is not valid UTF-8: {e}")))?;
    let mut rows: Vec<OwnedRow> = Vec::new();
    csv::parse_chunk(text, |row| {
        rows.push(owned_row(row));
    });
    Ok(rows)
}

/// Probe the left rows against a hash table built from the right side, emitting
/// joined rows per the join type. One-to-many fan-out is honored (a left row
/// matching N right rows yields N rows); unmatched rows are padded with empty
/// cells for left/right/full as appropriate.
fn join_rows(j: &JoinStmt, left: Vec<OwnedRow>, opts: &RunOpts) -> Result<Vec<OwnedRow>, Error> {
    let table = JoinTable::build(j, opts)?;
    let mut key = String::new();
    let mut matched = vec![false; table.right.len()];
    let mut out: Vec<OwnedRow> = Vec::new();
    for lrow in &left {
        table.join(j, lrow, &mut key, |matched_at, joined| {
            if let Some(ri) = matched_at {
                matched[ri] = true;
            }
            out.push(joined);
            Ok(())
        })?;
    }
    if j.join_type.keeps_right_unmatched() {
        for (ri, &m) in matched.iter().enumerate() {
            if !m {
                out.push(combine_right_only(j, &table.right[ri]));
            }
        }
    }
    Ok(out)
}

/// A join's right side, run through its sub-plan, with its rows indexed by
/// key.
struct JoinTable {
    right: Vec<OwnedRow>,
    /// Each key's right rows, in file order.
    index: HashMap<String, Vec<usize>>,
}

impl JoinTable {
    fn build(j: &JoinStmt, opts: &RunOpts) -> Result<JoinTable, Error> {
        let right = materialize_join_right(j, opts)?;
        let mut index: HashMap<String, Vec<usize>> = HashMap::new();
        let mut key = String::new();
        for (ri, row) in right.iter().enumerate() {
            encode_key(&mut key, row, &j.right_key_pos);
            index.entry(std::mem::take(&mut key)).or_default().push(ri);
        }
        Ok(JoinTable { right, index })
    }

    /// Hand `out` each row left row `row` joins into, with the matching
    /// right row's index: one per match, or for a left join the row with
    /// the right side empty when nothing matches (`key` is scratch).
    fn join<'a>(
        &self,
        j: &JoinStmt,
        row: &[Field<'a>],
        key: &mut String,
        mut out: impl FnMut(Option<usize>, Vec<Field<'a>>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        encode_key(key, row, &j.left_key_pos);
        let matches = self.index.get(key.as_str()).map_or(&[][..], Vec::as_slice);
        for &ri in matches {
            out(Some(ri), combine(j, row, Some(&self.right[ri])))?;
        }
        if matches.is_empty() && j.join_type.keeps_left_unmatched() {
            out(None, combine(j, row, None))?;
        }
        Ok(())
    }
}

/// Build a CSV-encoded key from `positions` of `row` into `key` (a missing
/// cell reads as empty), so commas/quotes in cells can't collide between keys.
fn encode_key(key: &mut String, row: &[Field], positions: &[usize]) {
    const BLANK: Field = Field::Str("");
    key.clear();
    csv::write_cells(key, positions.iter().map(|&p| row.get(p).unwrap_or(&BLANK)));
}

/// A joined output row: the left columns, then the right's emitted columns
/// (empty cells when `rrow` is `None`, i.e. an unmatched left row).
fn combine<'a>(
    j: &JoinStmt,
    lrow: &[Field<'a>],
    rrow: Option<&[Field<'static>]>,
) -> Vec<Field<'a>> {
    let mut out = Vec::with_capacity(j.left_ncols + j.right_emit_pos.len());
    for i in 0..j.left_ncols {
        out.push(lrow.get(i).cloned().unwrap_or(Field::Str("")));
    }
    for &p in &j.right_emit_pos {
        out.push(match rrow {
            Some(r) => r.get(p).cloned().unwrap_or(Field::Str("")),
            None => Field::Str(""),
        });
    }
    out
}

/// An unmatched right row (right/full join): left columns empty, except the left
/// key columns carry the equal right key value (coalesce), then the right cells.
fn combine_right_only(j: &JoinStmt, rrow: &[Field<'static>]) -> OwnedRow {
    let mut out: OwnedRow = vec![Field::Str(""); j.left_ncols];
    for (&lp, &rp) in j.left_key_pos.iter().zip(&j.right_key_pos) {
        if let Some(slot) = out.get_mut(lp) {
            *slot = rrow.get(rp).cloned().unwrap_or(Field::Str(""));
        }
    }
    for &p in &j.right_emit_pos {
        out.push(rrow.get(p).cloned().unwrap_or(Field::Str("")));
    }
    out
}

/// Drop duplicate rows in place, keeping the first occurrence. The dedup key is
/// the whole row when `positions` is empty, else those columns' cells; either
/// way it is built by CSV-encoding the cells so commas/quotes can't collide.
fn dedup_rows(rows: &mut Vec<OwnedRow>, positions: &[usize]) {
    let mut seen: HashSet<String> = HashSet::new();
    let mut key = String::new();
    rows.retain(|row| {
        uniq_key(&mut key, row, positions);
        first_seen(&mut seen, &key)
    });
}

/// Set `key` to what `uniq` tells rows apart by: the CSV-encoded cells at
/// `positions`, or the whole row when there are none.
fn uniq_key(key: &mut String, row: &[Field], positions: &[usize]) {
    if positions.is_empty() {
        key.clear();
        csv::write_row(key, row);
    } else {
        encode_key(key, row, positions);
    }
}

/// Whether `key` is new to `seen`, adding it if so.
fn first_seen(seen: &mut HashSet<String>, key: &str) -> bool {
    !seen.contains(key) && seen.insert(key.to_owned())
}

/// `row` with every cell owned, to outlive the chunk it was read from.
fn owned_row(row: &[Field]) -> OwnedRow {
    row.iter().map(|f| f.clone().into_owned()).collect()
}

/// Read all input rows as owned values.
fn materialize<R: BufRead>(chunk_size: usize, input: &mut R) -> Result<Vec<OwnedRow>, Error> {
    let mut rows: Vec<OwnedRow> = Vec::new();
    while let Some(chunk) = next_chunk(input, chunk_size)? {
        csv::parse_chunk(&chunk, |row| {
            rows.push(owned_row(row));
        });
    }
    Ok(rows)
}

/// Parse each row's numeric and auto keys once, then stable-sort. A cell is
/// never rewritten: a `=n` key's text (`007`) reaches the output as typed,
/// exactly as on the external path.
fn sort_rows(sort: &SortStmt, rows: &mut Vec<OwnedRow>) -> Result<(), Error> {
    if sort.all_lexical() {
        rows.sort_by(|a, b| sort.compare(a, &[], b, &[]));
        return Ok(());
    }
    let mut keyed: Vec<(Box<[Option<f64>]>, OwnedRow)> = Vec::with_capacity(rows.len());
    for r in rows.drain(..) {
        keyed.push((sort.row_key(&r)?, r));
    }
    keyed.sort_by(|(ka, a), (kb, b)| sort.compare(a, ka, b, kb));
    rows.extend(keyed.into_iter().map(|(_, r)| r));
    Ok(())
}

fn write_rows<W: Write>(output: &mut W, rows: &[OwnedRow]) -> Result<(), Error> {
    let mut buf = String::new();
    for row in rows {
        csv::write_row(&mut buf, row);
        if buf.len() >= 1 << 16 {
            output.write_all(buf.as_bytes())?;
            buf.clear();
        }
    }
    output.write_all(buf.as_bytes())?;
    Ok(())
}

/// What [`render`] knows about where its output will be shown.
#[derive(Clone, Copy, Debug, Default)]
pub struct Screen {
    /// The depth colour is drawn at, or `None` with colour off.
    pub color: Option<Depth>,
    /// The terminal's column count when the output is shown in one (`None`
    /// when stdout isn't a terminal): a chart's default width, and the width a
    /// table is fitted to.
    pub width: Option<usize>,
    /// Cut a `fmt` table's text columns so its lines fit `width`. For output
    /// shown on the terminal as it is, not through a pager that scrolls a wide
    /// table sideways.
    pub fit: bool,
    /// Make a `fmt` table's web addresses clickable (OSC 8 hyperlinks), for a
    /// terminal, or a pager, that shows them as links and not as escapes.
    pub links: bool,
    /// The background every other data row of a `fmt` table is shaded with,
    /// or `None` for no stripes.
    pub stripe: Option<Rgb>,
}

/// Render `text`, the CSV a run wrote or the input copied as it is (see
/// [`copy_rows`]), to `output`, applying the plan's colour rules (when the
/// screen has colour) and aligning columns when the plan's output is
/// `Aligned`. Width is measured by *visible* characters, so ANSI escapes never
/// throw off alignment.
pub fn render<W: Write>(
    text: &str,
    plan: &Plan,
    screen: &Screen,
    output: &mut W,
) -> Result<(), Error> {
    let color = screen.color;
    // The graph sink draws a chart from the buffered output instead of emitting
    // rows; it takes precedence over alignment/colour (which become no-ops).
    if let Some(g) = &plan.graph {
        return render_graph(text, g, color, screen.width, output);
    }
    let aligned = matches!(plan.output, OutputFormat::Aligned(_));
    let depth = color.unwrap_or(Depth::Truecolor);
    let want_color = color.is_some() && !plan.colors.is_empty();
    if !aligned && !want_color {
        // Nothing to do but copy the bytes through (the caller only buffers when
        // there is something to render, so this is just a safety net).
        output.write_all(text.as_bytes())?;
        return Ok(());
    }
    // The cells borrow from `text`; only a cell the parser had to rewrite
    // (an escaped quote) has its own copy. They are kept in one list, row
    // after row, with where each row ends.
    let mut cells: Vec<Cow<str>> = Vec::new();
    let mut ends: Vec<usize> = Vec::new();
    csv::parse_chunk(text, |r| {
        cells.extend(r.drain(..).map(Field::into_text));
        ends.push(cells.len());
    });

    let styles = if want_color {
        Some(compute_styles(&plan.colors, &row_slices(&cells, &ends)))
    } else {
        None
    };
    match plan.output {
        OutputFormat::Aligned(table) => {
            let numeric = numeric_columns(&row_slices(&cells, &ends));
            shorten_numbers(&mut cells, &ends, &numeric, table);
            let rows = row_slices(&cells, &ends);
            // Only a table that asked for stripes (`fmt -s`) gets them.
            let screen = Screen {
                stripe: screen.stripe.filter(|_| table.stripes),
                ..*screen
            };
            align_and_write(&rows, &numeric, styles.as_deref(), &screen, output)
        }
        OutputFormat::Csv => {
            write_csv_colored(&row_slices(&cells, &ends), styles.as_deref(), depth, output)
        }
    }
}

/// Draw the `graph` sink's chart from the buffered CSV output. The plan ran
/// normally to produce rows (header + data); this collects the charted columns
/// into the chart model (dropping non-numeric/empty cells loudly) and hands the
/// frame plus the data to the consumer its [`chart::Dest`] names: `--data`
/// writes the chart's own rows as CSV ([`chart::to_csv`]), `--svg` an SVG
/// document ([`crate::svg::render`]), and otherwise the chart is drawn in the
/// terminal ([`crate::graph::render`]).
fn render_graph<W: Write>(
    text: &str,
    g: &GraphSpec,
    color: Option<Depth>,
    term_width: Option<usize>,
    output: &mut W,
) -> Result<(), Error> {
    let mut frame = chart::frame(g, term_width, color);
    let collected = chart::collect(text, g, &frame);
    // What the collector could not use, said out loud under the chart: one
    // wording and one order, whatever kind dropped what.
    frame.notes = collected.drops.notes();
    let drawn = match frame.dest {
        chart::Dest::Data => chart::to_csv(&collected.data),
        chart::Dest::Svg => crate::svg::render(&frame, &collected.data),
        chart::Dest::Terminal => crate::graph::render(&frame, &collected.data),
    };
    output.write_all(drawn.as_bytes())?;
    Ok(())
}

/// The per-cell [`Style`] grid (`[row][col]`) for the colour rules over `rows`.
/// The header row (index 0) is never styled. Rules apply in order; each layers
/// onto what earlier rules set (last wins per attribute).
///
/// Best-effort: a predicate that errors on a row (e.g. a non-numeric cell in a
/// numeric comparison) leaves that row unpainted rather than aborting — colour
/// is a cosmetic overlay, so one bad cell shouldn't kill the whole output. A
/// predicate that reads such a cell through `prev()` errors on the row below
/// it too.
pub(crate) fn compute_styles(rules: &[ColorRule], rows: &[&[Cow<str>]]) -> Vec<Vec<Style>> {
    let ncols = rows.iter().map(|row| row.len()).max().unwrap_or(0);
    let mut styles = vec![vec![Style::default(); ncols]; rows.len()];
    for rule in rules {
        match rule {
            ColorRule::Predicate { scope, style, expr } => {
                // Reuse two row buffers across all rows (cells borrow from `rows`,
                // so they just hold &str views — two allocs per rule, not per
                // row). `prev_row` is the output row above, for `prev()`; the
                // row's index is its `rownum()`, the header being row 0.
                let mut frow: Vec<Field> = Vec::new();
                let mut prev_row: Vec<Field> = Vec::new();
                for (ri, row) in rows.iter().enumerate().skip(1) {
                    std::mem::swap(&mut frow, &mut prev_row);
                    frow.clear();
                    frow.extend(row.iter().map(|s| Field::Str(s)));
                    let ctx = EvalCtx {
                        prev_row: (ri > 1).then_some(prev_row.as_slice()),
                        rownum: ri as u64,
                        errors_dropped: true,
                    };
                    if !matches!(expr.eval(&frow, &ctx), Ok(true)) {
                        continue;
                    }
                    match scope {
                        ColorScope::Row => {
                            for cell in &mut styles[ri] {
                                *cell = cell.over(*style);
                            }
                        }
                        ColorScope::Cell(c) => {
                            if let Some(cell) = styles[ri].get_mut(c.pos) {
                                *cell = cell.over(*style);
                            }
                        }
                    }
                }
            }
            ColorRule::Gradient { col, ramp, bounds } => {
                let (lo, hi) = (*bounds).unwrap_or_else(|| column_minmax(rows, col.pos));
                for (ri, row) in rows.iter().enumerate().skip(1) {
                    if let Some(v) = row.get(col.pos).and_then(|c| Field::Str(c).num_opt())
                        && let Some(cell) = styles[ri].get_mut(col.pos)
                    {
                        *cell = cell.over(ramp.at(v, lo, hi));
                    }
                }
            }
        }
    }
    styles
}

/// The rows of `cells`, each ending where `ends` says.
fn row_slices<'c, 'a>(cells: &'c [Cow<'a, str>], ends: &[usize]) -> Vec<&'c [Cow<'a, str>]> {
    let mut start = 0;
    ends.iter()
        .map(|&end| {
            let row = &cells[start..end];
            start = end;
            row
        })
        .collect()
}

/// Default gradient bounds: the min/max over the column's *parseable* cells —
/// exactly the cells the gradient will paint (same `trim().parse` test as
/// `compute_styles`). Computed directly rather than via `ColStats`, whose
/// numeric range is `None` for a column with any non-numeric cell; that would
/// collapse the bounds to `0..1` and clamp every real value to the hi colour.
/// Falls back to `0..1` when no cell parses (then nothing is painted anyway).
fn column_minmax(rows: &[&[Cow<str>]], pos: usize) -> (f64, f64) {
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for row in rows.iter().skip(1) {
        if let Some(v) = row.get(pos).and_then(|c| Field::Str(c).num_opt()) {
            lo = lo.min(v);
            hi = hi.max(v);
        }
    }
    if lo <= hi { (lo, hi) } else { (0.0, 1.0) }
}

/// Look up the style for cell `[ri][ci]`, defaulting to empty.
#[inline]
fn style_at(styles: Option<&[Vec<Style>]>, ri: usize, ci: usize) -> Style {
    styles
        .and_then(|s| s.get(ri))
        .and_then(|r| r.get(ci))
        .copied()
        .unwrap_or_default()
}

/// Which columns are numeric: every data cell reads as a number (blanks
/// allowed, but at least one must be a real number).
pub(crate) fn numeric_columns(rows: &[&[Cow<str>]]) -> Vec<bool> {
    let ncols = rows.iter().map(|row| row.len()).max().unwrap_or(0);
    (0..ncols)
        .map(|i| {
            let mut saw_number = false;
            for row in rows.iter().skip(1) {
                let cell = field::trim_cell(row.get(i).map_or("", |c| c.as_ref()));
                if cell.is_empty() {
                    continue;
                }
                if !is_plain_decimal(cell) && cell.parse::<f64>().is_err() {
                    return false;
                }
                saw_number = true;
            }
            saw_number
        })
        .collect()
}

/// Whether `s` is a sign, if any, then digits with at most one `.` among
/// them: text that always reads as a number, told without reading it.
fn is_plain_decimal(s: &str) -> bool {
    let digits = s.strip_prefix(['-', '+']).unwrap_or(s).as_bytes();
    let mut point = false;
    let mut digit = false;
    for &b in digits {
        match b {
            b'0'..=b'9' => digit = true,
            b'.' if !point => point = true,
            _ => return false,
        }
    }
    digit
}

/// Rewrite the data cells of the `numeric` columns as `table` shows them (see
/// [`field::table_num`]).
fn shorten_numbers(cells: &mut [Cow<str>], ends: &[usize], numeric: &[bool], table: TableOpts) {
    if table.decimals.is_none() && !table.human {
        return;
    }
    // Every row after the header.
    for (&start, &end) in ends.iter().zip(ends.iter().skip(1)) {
        for (cell, _) in cells[start..end]
            .iter_mut()
            .zip(numeric)
            .filter(|(_, n)| **n)
        {
            if let Some(short) = field::table_num(cell, table.decimals, table.human) {
                *cell = Cow::Owned(short);
            }
        }
    }
}

/// Whitespace-align columns (`fmt` / `column -t`): each column padded to its
/// widest cell, two spaces between. A `numeric` column is right-justified;
/// text columns left-justified, trailing column unpadded. Padding is by visible
/// width; the painted text carries the colour.
/// With colour on the header row is bold; only a stripe colours an empty cell.
/// When the screen fits tables, text columns are cut so the lines fit its width
/// (see [`fit_widths`]); when it shows links, a web address links to itself,
/// whole even when its text is cut. With a stripe, every other data row is
/// shaded with it from its first cell to the table's right edge, under whatever
/// the rules paint there.
fn align_and_write<W: Write>(
    rows: &[&[Cow<str>]],
    numeric: &[bool],
    styles: Option<&[Vec<Style>]>,
    screen: &Screen,
    output: &mut W,
) -> Result<(), Error> {
    let color = screen.color;
    let fit_to = screen.width.filter(|_| screen.fit);
    let ncols = rows.iter().map(|row| row.len()).max().unwrap_or(0);
    let mut widths = vec![0usize; ncols];
    // Each cell's width, row after row, for writing it.
    // `u32::MAX` for a cell too wide to keep, measured again.
    let mut cell_widths: Vec<u32> = Vec::with_capacity(rows.iter().map(|row| row.len()).sum());
    for row in rows {
        for (i, field) in row.iter().enumerate() {
            let w = vis_width(field);
            widths[i] = widths[i].max(w);
            cell_widths.push(u32::try_from(w).unwrap_or(u32::MAX));
        }
    }
    let mut cell_widths = cell_widths.into_iter();
    let bold = Style {
        bold: true,
        ..Style::default()
    };
    // The first data row and every other one after it.
    let shade = |ri: usize| {
        let bg = screen
            .stripe
            .filter(|_| color.is_some() && !ri.is_multiple_of(2));
        Style {
            bg: bg.map(Color::Rgb),
            ..Style::default()
        }
    };

    if let Some(width) = fit_to {
        widths = fit_widths(&widths, numeric, width);
    }

    let mut line = String::new();
    for (ri, row) in rows.iter().enumerate() {
        line.clear();
        // Where the last cell with something in it ends: the line stops
        // there, so empty cells at its end leave no padding behind.
        let mut end = 0;
        let shade = shade(ri);
        let shade_start = color.and_then(|depth| shade.start(depth));
        for (i, field) in row.iter().enumerate() {
            if i > 0 {
                push_gap(&mut line, 2, shade_start.as_deref());
            }
            let w = match cell_widths.next().expect("a width for every cell") {
                u32::MAX => vis_width(field),
                w => w as usize,
            };
            // Most cells fit, and only a wider one is cut.
            let (text, shown) = if w <= widths[i] {
                (Cow::Borrowed(&**field), w)
            } else {
                let text = cut(field, widths[i]);
                let w = vis_width(&text);
                (text, w)
            };
            let pad = widths[i].saturating_sub(shown);
            let has_content = !text.is_empty();
            if numeric[i] {
                // Right-justify: pad on the left.
                push_gap(&mut line, pad, shade_start.as_deref());
            }
            let link = screen.links && ri > 0 && is_web_address(field);
            if link {
                push_link_start(&mut line, field);
            }
            match color {
                Some(depth) if has_content => {
                    let mut style = shade.over(style_at(styles, ri, i));
                    if ri == 0 {
                        style = style.over(bold);
                    }
                    style.paint_into(&text, depth, &mut line);
                }
                Some(_) | None => line.push_str(&text),
            }
            if link {
                line.push_str(LINK_END);
            }
            if has_content {
                end = line.len();
            }
            if !numeric[i] {
                // Left-justify: pad on the right.
                push_gap(&mut line, pad, shade_start.as_deref());
            }
        }
        if shade.is_empty() {
            line.truncate(end);
        } else {
            // A short row's missing cells, blank, so the band still reaches
            // the table's edge.
            let missing: usize = widths[row.len()..].iter().map(|w| w + 2).sum();
            push_gap(&mut line, missing, shade_start.as_deref());
        }
        line.push('\n');
        output.write_all(line.as_bytes())?;
    }
    Ok(())
}

/// Push `n` spaces between or around cells onto `line`, shaded with the
/// row's `shade` escape when it has one.
fn push_gap(line: &mut String, n: usize, shade: Option<&str>) {
    if n == 0 {
        return;
    }
    if let Some(start) = shade {
        line.push_str(start);
    }
    line.extend(std::iter::repeat_n(' ', n));
    if shade.is_some() {
        line.push_str(color::RESET);
    }
}

/// Whether a cell is a web address a terminal can open: `http://` or
/// `https://` and more, with no spaces or control characters. The last
/// condition also keeps the cell from ending the link's escape early.
fn is_web_address(cell: &str) -> bool {
    let rest = cell
        .strip_prefix("https://")
        .or_else(|| cell.strip_prefix("http://"));
    rest.is_some_and(|r| !r.is_empty())
        && !cell.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Push the start of a link to `url` onto `line`: what follows, up to
/// [`LINK_END`], is an OSC 8 hyperlink, which a terminal that knows them shows
/// as that text and opens on a click, and one that does not ignores.
fn push_link_start(line: &mut String, url: &str) {
    line.push_str("\x1b]8;;");
    line.push_str(url);
    line.push_str("\x1b\\");
}

/// The end of a link [`push_link_start`] began.
const LINK_END: &str = "\x1b]8;;\x1b\\";

/// The narrowest a text column is cut to when fitting a table: past this a cut
/// cell says too little to be worth it, so the lines are left to wrap instead.
const MIN_FIT: usize = 8;

/// Column `widths` cut down so a table's lines, two spaces between columns,
/// fit `width`. Every text column wider than one cap is cut to it, the widest
/// cap that fits, but never below [`MIN_FIT`]. Numeric columns keep their
/// width: a number cut short reads as a different number.
fn fit_widths(widths: &[usize], numeric: &[bool], width: usize) -> Vec<usize> {
    let capped = |cap: usize| -> Vec<usize> {
        widths
            .iter()
            .zip(numeric)
            .map(|(&w, &num)| if num { w } else { w.min(cap) })
            .collect()
    };
    let line = |cap: usize| capped(cap).iter().sum::<usize>() + 2 * widths.len().saturating_sub(1);
    let widest = widths
        .iter()
        .zip(numeric)
        .filter(|(_, num)| !**num)
        .map(|(&w, _)| w)
        .max()
        .unwrap_or(0);
    if line(widest) <= width {
        return widths.to_vec();
    }
    // The widest cap in [MIN_FIT, widest) that fits; the line only grows with
    // the cap, so a binary search finds it.
    let (mut lo, mut hi) = (MIN_FIT, widest);
    if line(lo) > width {
        return capped(MIN_FIT);
    }
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if line(mid) <= width {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    capped(lo)
}

/// `text` cut to at most `width` display columns, ending in `…` when anything
/// was cut. The kept text is measured whole, the way the column's width was,
/// since a glyph's width can depend on what follows it (an emoji's
/// presentation selector); a glyph that would straddle the limit is left out.
fn cut(text: &str, width: usize) -> Cow<'_, str> {
    if vis_width(text) <= width {
        return text.into();
    }
    // The longest prefix that leaves a column for the ellipsis, found by
    // bisecting the char boundaries after doubling a byte limit to bound the
    // search to about the part that is kept. A prefix nearly always grows
    // wider as it grows; where it does not (a text presentation selector can
    // narrow a glyph), the search may stop a little short, but it only ever
    // ends on a prefix it measured and found to fit.
    let fits = |end: usize| vis_width(&text[..end]) < width;
    if !fits(0) {
        return "…".into();
    }
    let mut limit = width;
    while limit < text.len() && fits(text.floor_char_boundary(limit)) {
        limit *= 2;
    }
    let limit = text.floor_char_boundary(limit.min(text.len()));
    let ends: Vec<usize> = text[..limit]
        .char_indices()
        .map(|(i, _)| i)
        .chain([limit])
        .collect();
    // `ends[fit]` fits; nothing past `ends[short]` is known to.
    let (mut fit, mut short) = (0, ends.len());
    while short - fit > 1 {
        let mid = fit + (short - fit) / 2;
        if fits(ends[mid]) {
            fit = mid;
        } else {
            short = mid;
        }
    }
    let end = ends[fit];
    format!("{}…", &text[..end]).into()
}

/// Write CSV rows with each cell painted by its style (for colouring plain,
/// non-aligned output).
fn write_csv_colored<W: Write>(
    rows: &[&[Cow<str>]],
    styles: Option<&[Vec<Style>]>,
    depth: Depth,
    output: &mut W,
) -> Result<(), Error> {
    let mut line = String::new();
    // The style painted last and its escape, for the next cell in that style.
    let (mut last, mut start) = (None, String::new());
    for (ri, row) in rows.iter().enumerate() {
        line.clear();
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                line.push(',');
            }
            let style = style_at(styles, ri, i);
            if style.is_empty() {
                csv::write_text(&mut line, cell);
                continue;
            }
            if last != Some(style) {
                last = Some(style);
                start.clear();
                style.start_into(depth, &mut start);
            }
            line.push_str(&start);
            csv::write_text(&mut line, cell);
            line.push_str(color::RESET);
        }
        line.push('\n');
        output.write_all(line.as_bytes())?;
    }
    Ok(())
}

/// Render a resolved plan for `--explain`: stages, their statements, and
/// the column positions each one resolved to.
pub fn describe(plan: &Plan) -> String {
    let mut out = String::new();
    for (i, stage) in plan.stages.iter().enumerate() {
        let n = i + 1;
        match stage {
            Stage::Transform(stmts) => {
                out.push_str(&format!("stage {n} (transform):\n"));
                for (j, stmt) in stmts.iter().enumerate() {
                    out.push_str(&format!("  {n}.{} {}\n", j + 1, describe_stmt(stmt)));
                }
            }
            Stage::Sort(sort) => {
                out.push_str(&format!("stage {n} (sort):\n"));
                out.push_str(&format!("  {n}.1 {}\n", describe_sort(sort)));
            }
            Stage::Head(limit) => {
                out.push_str(&format!("stage {n} (head):\n  {n}.1 head {limit}\n"));
            }
            Stage::Tail(limit) => {
                out.push_str(&format!("stage {n} (tail):\n  {n}.1 tail {limit}\n"));
            }
            Stage::DropLast(limit) => {
                out.push_str(&format!(
                    "stage {n} (drop-last):\n  {n}.1 drop last {limit} (head -n -{limit})\n"
                ));
            }
            Stage::Skip(count) => {
                out.push_str(&format!(
                    "stage {n} (skip):\n  {n}.1 skip {count} (tail -n +{})\n",
                    count + 1
                ));
            }
            Stage::Context(c) => {
                out.push_str(&format!("stage {n} (select with context):\n"));
                out.push_str(&format!(
                    "  {n}.1 {} (-B {} -A {})\n",
                    describe_stmt(&c.select),
                    c.before,
                    c.after
                ));
            }
            Stage::Uniq(u) => {
                out.push_str(&format!("stage {n} (uniq):\n"));
                let by = if u.positions.is_empty() {
                    "whole row".to_string()
                } else {
                    format!("{:?} (positions {:?})", u.cols, u.positions)
                };
                out.push_str(&format!("  {n}.1 uniq by {by}\n"));
            }
            Stage::Stats(s) => {
                out.push_str(&format!("stage {n} (stats):\n"));
                out.push_str(&format!(
                    "  {n}.1 stats {:?} (positions {:?})\n",
                    s.cols, s.positions
                ));
            }
            Stage::Group(g) => {
                out.push_str(&format!("stage {n} (group):\n"));
                out.push_str(&format!(
                    "  {n}.1 keys {:?} (positions {:?})\n",
                    g.keys, g.key_positions
                ));
                let aggs: Vec<String> = g
                    .aggs
                    .iter()
                    .map(|a| {
                        let spec = match &a.col {
                            Some(c) => format!("{}({c})", a.func.name()),
                            None => a.func.name().to_string(),
                        };
                        format!("{}={spec}", a.name.as_deref().unwrap_or("?"))
                    })
                    .collect();
                out.push_str(&format!("  {n}.2 agg {aggs:?}\n"));
            }
            Stage::Join(j) => {
                out.push_str(&format!("stage {n} (join {}):\n", j.join_type.label()));
                let keys: Vec<String> = j
                    .keys
                    .iter()
                    .map(|(l, r)| {
                        if l == r {
                            l.clone()
                        } else {
                            format!("{l}={r}")
                        }
                    })
                    .collect();
                out.push_str(&format!(
                    "  {n}.1 join {} on {} (left keys {:?}, right keys {:?})\n",
                    j.file,
                    keys.join(","),
                    j.left_key_pos,
                    j.right_key_pos
                ));
                out.push_str(&format!(
                    "  {n}.1 emit right positions {:?}\n",
                    j.right_emit_pos
                ));
                if !j.right_plan.stages.is_empty() {
                    out.push_str("  right sub-pipeline:\n");
                    for line in describe(&j.right_plan).lines() {
                        out.push_str(&format!("    {line}\n"));
                    }
                }
            }
        }
    }
    match plan.output {
        OutputFormat::Csv => {}
        OutputFormat::Aligned(table) => {
            out.push_str("output: aligned");
            if table.stripes {
                out.push_str(", striped");
            }
            match table.decimals {
                Some(n) => out.push_str(&format!(", up to {n} decimals")),
                None => out.push_str(", every digit"),
            }
            if table.human {
                out.push_str(", k/M/G/T/P/E suffixes");
            }
            out.push('\n');
        }
    }
    for rule in &plan.colors {
        out.push_str(&describe_color(rule));
    }
    if let Some(g) = &plan.graph {
        let kind = g.kind.name();
        let cols: Vec<&str> = g.cols.iter().map(|c| &*c.name).collect();
        out.push_str(&format!("graph: {kind} {cols:?}"));
        out.push_str(&describe_graph_opts(&g.opts));
        out.push('\n');
    }
    out
}

/// The chart options that are not the defaults, as ` word` or ` key=value` in
/// one fixed order — what `--explain` adds after the kind and its columns. An
/// option nobody set says nothing, so a plain chart stays a short line while a
/// tuned one reads back everything that shapes it.
fn describe_graph_opts(o: &GraphOpts) -> String {
    let scale = GraphOpts::default().scale;
    let range = |r: Option<(f64, f64)>, axis: &str| r.map(|(lo, hi)| format!("{axis}={lo}:{hi}"));
    [
        o.bins.map(|b| format!("bins={b}")),
        o.width.map(|w| format!("w={w}")),
        o.height.map(|h| format!("h={h}")),
        (o.scale != scale).then(|| format!("scale={}", o.scale)),
        // Quoted: a title or an axis caption is free text, so `title=z by
        // row` would read as three options.
        o.title.as_ref().map(|t| format!("title={t:?}")),
        o.ascii.then(|| "ascii".to_string()),
        range(o.xrange, "x"),
        range(o.yrange, "y"),
        o.log.then(|| "log".to_string()),
        o.xlabel.as_ref().map(|t| format!("xlabel={t:?}")),
        o.ylabel.as_ref().map(|t| format!("ylabel={t:?}")),
        o.data.then(|| "data".to_string()),
        o.svg.then(|| "svg".to_string()),
        o.ramp.map(|r| format!("ramp={r}")),
        o.color_by.as_ref().map(|c| format!("color_by={}", c.name)),
    ]
    .into_iter()
    .flatten()
    .map(|opt| format!(" {opt}"))
    .collect()
}

fn describe_color(rule: &ColorRule) -> String {
    match rule {
        ColorRule::Predicate { scope, style, expr } => {
            let tgt = match scope {
                ColorScope::Row => "row".to_string(),
                ColorScope::Cell(c) => format!("cell {}[{}]", c.name, c.pos),
            };
            format!("color {tgt} {style} when {}\n", fmt_expr(expr))
        }
        ColorRule::Gradient { col, ramp, bounds } => {
            let b = match bounds {
                Some((lo, hi)) => format!("{lo}..{hi}"),
                None => "auto".to_string(),
            };
            format!(
                "color gradient {}[{}] {ramp} bounds {b}\n",
                col.name, col.pos
            )
        }
    }
}

fn describe_stmt(stmt: &Stmt) -> String {
    match stmt {
        Stmt::Cols(p) => {
            let verb = if p.exclude { "drop-cols" } else { "cols" };
            format!("{verb} -> keep positions {:?}", p.positions)
        }
        Stmt::Select(e) => format!("select {}", fmt_expr(e)),
        Stmt::Rename(r) => format!("rename {:?}", r.pairs),
        Stmt::Suffix(s) => format!("suffix {:?} except {:?}", s.suffix, s.keys),
        Stmt::Add(a) => {
            let target = match a.pos {
                AddPos::Replace(i) => format!("{}[{i}]", a.name),
                AddPos::Append(_) => format!("{} (append)", a.name),
            };
            format!("add {target} = {}", fmt_valexpr(&a.expr))
        }
    }
}

fn fmt_valexpr(e: &ValExpr) -> String {
    match e {
        ValExpr::Col(c) => format!("{}[{}]", c.name, c.pos),
        ValExpr::Num(n) => n.to_string(),
        ValExpr::Word(w, _) => w.clone(),
        ValExpr::Str(s) => format!("{s:?}"),
        ValExpr::Neg(e, _) => format!("(neg {})", fmt_valexpr(e)),
        ValExpr::Arith { op, lhs, rhs, .. } => {
            format!(
                "({} {} {})",
                op.symbol(),
                fmt_valexpr(lhs),
                fmt_valexpr(rhs)
            )
        }
        ValExpr::Concat(parts, _) => format!("(++ {})", fmt_valexpr_list(parts)),
        ValExpr::Func(f, args, _) => format!("({} {})", f.name(), fmt_valexpr_list(args)),
        ValExpr::Bool(b, _) => format!("(bool {})", fmt_expr(b)),
        ValExpr::Cond {
            test, then_, else_, ..
        } => format!(
            "(if {} {} {})",
            fmt_expr(test),
            fmt_valexpr(then_),
            fmt_valexpr(else_)
        ),
        ValExpr::Prev(c) => format!("(prev {}[{}])", c.name, c.pos),
        ValExpr::Rownum => "(rownum)".to_string(),
    }
}

fn fmt_valexpr_list(es: &[ValExpr]) -> String {
    es.iter().map(fmt_valexpr).collect::<Vec<_>>().join(" ")
}

fn describe_sort(sort: &SortStmt) -> String {
    let keys: Vec<String> = sort
        .keys
        .iter()
        .map(|k| {
            let mut s = format!("{}[{}]", k.name, k.pos);
            if k.descending {
                s.push_str(" reverse");
            }
            s.push_str(match k.mode {
                SortMode::Numeric => " numeric",
                SortMode::Lexical => " lexical",
                SortMode::Auto => " auto",
            });
            s
        })
        .collect();
    format!("sort {}", keys.join(", "))
}

fn fmt_expr(e: &BoolExpr) -> String {
    match e {
        BoolExpr::And(es) => format!("(and {})", fmt_list(es)),
        BoolExpr::Or(es) => format!("(or {})", fmt_list(es)),
        BoolExpr::Not(e) => format!("(not {})", fmt_expr(e)),
        // The `:num`/`:str`/`:auto` tag exposes how the comparison orders its
        // operands — numeric coercion, lexical text, or the per-row auto-detect
        // two untyped columns get for an ordering — so the mode is never a
        // surprise.
        BoolExpr::Cmp(c) | BoolExpr::CmpPrev(c) => format!(
            "({} {} {} :{})",
            cmp_symbol(c.op),
            fmt_valexpr(&c.lhs),
            fmt_valexpr(&c.rhs),
            match c.mode {
                CmpMode::Numeric => "num",
                CmpMode::String => "str",
                CmpMode::Auto => "auto",
            }
        ),
        BoolExpr::Match { col, negate, .. } => {
            let op = if *negate { "!~" } else { "=~" };
            format!("({op} {}[{}] /regex/)", col.name, col.pos)
        }
        BoolExpr::Affix { col, needle, kind } => {
            format!("({} {}[{}] {needle:?})", kind.symbol(), col.name, col.pos)
        }
    }
}

fn fmt_list(es: &[BoolExpr]) -> String {
    es.iter().map(fmt_expr).collect::<Vec<_>>().join(" ")
}

fn cmp_symbol(op: CmpOp) -> &'static str {
    match op {
        CmpOp::Eq => "==",
        CmpOp::Ne => "!=",
        CmpOp::Lt => "<",
        CmpOp::Gt => ">",
        CmpOp::Le => "<=",
        CmpOp::Ge => ">=",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::parse;

    /// Parse, resolve against the input's header, and run end to end.
    fn run_str(script: &str, input: &str) -> Result<String, Error> {
        run_with(script, input, 1, 1_000_000)
    }

    #[cfg(feature = "parquet")]
    #[test]
    fn partition_row_groups_covers_all_groups_contiguously() {
        // For every (n>=1, threads): blocks are non-empty, number min(threads,n),
        // and flatten to exactly 0..n in order (contiguous, no gaps/overlaps).
        for (n, threads) in [(1, 1), (1, 4), (3, 5), (7, 3), (8, 8), (10, 4)] {
            let blocks = partition_row_groups(n, threads);
            assert_eq!(blocks.len(), threads.min(n).max(1), "n={n} t={threads}");
            assert!(blocks.iter().all(|b| !b.is_empty()), "n={n} t={threads}");
            let flat: Vec<usize> = blocks.into_iter().flatten().collect();
            assert_eq!(flat, (0..n).collect::<Vec<_>>(), "n={n} t={threads}");
        }
    }

    #[test]
    fn save_cells_copies_only_the_named_cells() {
        let mut saved: OwnedRow = Vec::new();
        save_cells(&mut saved, &[Field::Str("a"), Field::Num(2.0)], &[1, 3]);
        assert_eq!(
            format!("{saved:?}"),
            r#"[Str(""), Num(2.0), Str(""), Owned("")]"#
        );
        // A second row overwrites the named cells, and only those.
        save_cells(
            &mut saved,
            &[
                Field::Str("b"),
                Field::Str("x"),
                Field::Str("y"),
                Field::Str("z"),
            ],
            &[1, 3],
        );
        assert_eq!(
            format!("{saved:?}"),
            r#"[Str(""), Owned("x"), Str(""), Owned("z")]"#
        );
    }

    #[test]
    fn prev_reads_the_row_above_after_a_rownum_only_statement() {
        let out = run_str(
            "add r = rownum() | add d = r - prev(r) | add p = prev(a)",
            "a\nx\ny\nz\n",
        )
        .unwrap();
        assert_eq!(out, "a,r,d,p\nx,1,0,x\ny,2,1,x\nz,3,1,y\n");
    }

    fn run_with(
        script: &str,
        input: impl AsRef<[u8]>,
        threads: usize,
        chunk: usize,
    ) -> Result<String, Error> {
        let mut out = Vec::new();
        run_with_into(script, input, threads, chunk, &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }

    /// [`run_with`], writing to `out`.
    fn run_with_into<W: Write + Send>(
        script: &str,
        input: impl AsRef<[u8]>,
        threads: usize,
        chunk: usize,
        out: &mut W,
    ) -> Result<(), Error> {
        let mut plan = parse(script)?;
        prepare_joins(&mut plan)?;
        // Big enough for a whole chunk, so one read can fill it.
        let mut reader = io::BufReader::with_capacity(chunk.max(8 << 10), input.as_ref());
        let header = read_header(&mut reader)?;
        let out_header = plan.resolve(&header)?;
        let opts = RunOpts {
            chunk_size: chunk,
            threads,
            temp_dir: std::env::temp_dir(),
            sort_buffer: crate::sort::DEFAULT_BUDGET_BYTES,
            shard_bytes: DEFAULT_SHARD_BYTES,
        };
        run(&plan, &out_header, &opts, &mut reader, out)
    }

    #[test]
    fn a_select_with_context_runs_in_the_ordered_chain() {
        let plan = parse("select -B 1 v == 1").unwrap();
        let opts = RunOpts {
            chunk_size: 1 << 20,
            threads: 4,
            temp_dir: std::env::temp_dir(),
            sort_buffer: crate::sort::DEFAULT_BUDGET_BYTES,
            shard_bytes: DEFAULT_SHARD_BYTES,
        };
        let (chain, rest) = RowChain::front(&plan.stages, &opts);
        assert!(chain.preferred() && rest.is_empty());
    }

    /// Run a sort plan with a tiny sort buffer so the external merge (temp-file
    /// spilling) path is exercised end to end.
    fn run_spilled(script: &str, input: &str) -> Result<String, Error> {
        let mut plan = parse(script)?;
        let mut reader = io::BufReader::new(input.as_bytes());
        let header = read_header(&mut reader)?;
        let out_header = plan.resolve(&header)?;
        let mut out = Vec::new();
        let opts = RunOpts {
            chunk_size: 64,
            threads: 1,
            temp_dir: std::env::temp_dir(),
            sort_buffer: 1, // spill after every row
            shard_bytes: DEFAULT_SHARD_BYTES,
        };
        run(&plan, &out_header, &opts, &mut reader, &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }

    /// Run a script into a buffer, then render it (optionally with colour),
    /// as if stdout were not a terminal (no default chart width).
    fn render_str(script: &str, input: &str, color: bool) -> String {
        render_str_term(script, input, color, None)
    }

    /// `render_str`, but with a chosen terminal width (for the `graph` sink's
    /// default chart size).
    fn render_str_term(
        script: &str,
        input: &str,
        color: bool,
        term_width: Option<usize>,
    ) -> String {
        let screen = Screen {
            color: color.then_some(Depth::Truecolor),
            width: term_width,
            fit: false,
            links: false,
            stripe: None,
        };
        render_on(script, input, &screen)
    }

    /// Run a script into a buffer, then render it for `screen`.
    fn render_on(script: &str, input: &str, screen: &Screen) -> String {
        let mut plan = parse(script).unwrap();
        let mut reader = io::BufReader::new(input.as_bytes());
        let header = read_header(&mut reader).unwrap();
        let out_header = plan.resolve(&header).unwrap();
        let opts = RunOpts {
            chunk_size: 1_000_000,
            threads: 1,
            temp_dir: std::env::temp_dir(),
            sort_buffer: crate::sort::DEFAULT_BUDGET_BYTES,
            shard_bytes: DEFAULT_SHARD_BYTES,
        };
        let mut buf = Vec::new();
        run(&plan, &out_header, &opts, &mut reader, &mut buf).unwrap();
        let mut out = Vec::new();
        render(std::str::from_utf8(&buf).unwrap(), &plan, screen, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    const INPUT: &str = "id,fieldA,countZ\n1,t,5\n2,f,0\n3,t,0\n4,t,9\n";

    #[test]
    fn cols_reorder_and_drop() {
        assert_eq!(
            run_str("cols countZ,id", INPUT).unwrap(),
            "countZ,id\n5,1\n0,2\n0,3\n9,4\n"
        );
        assert_eq!(
            run_str("cols -v fieldA", INPUT).unwrap(),
            "id,countZ\n1,5\n2,0\n3,0\n4,9\n"
        );
    }

    #[test]
    fn select_string_and_implicit_numeric() {
        assert_eq!(
            run_str("select fieldA == 't'", INPUT).unwrap(),
            "id,fieldA,countZ\n1,t,5\n3,t,0\n4,t,9\n"
        );
        // Implicit numeric: no cast needed.
        assert_eq!(
            run_str("select fieldA == 't' && countZ > 0", INPUT).unwrap(),
            "id,fieldA,countZ\n1,t,5\n4,t,9\n"
        );
    }

    #[test]
    fn numeric_sort_then_filter() {
        // sort by countZ descending, numerically; output numbers print cleanly.
        assert_eq!(
            run_str("sort countZ=nr", INPUT).unwrap(),
            "id,fieldA,countZ\n4,t,9\n1,t,5\n2,f,0\n3,t,0\n"
        );
    }

    #[test]
    fn pipeline_with_sort_stage_split() {
        // filter, sort, then drop a column — three stages.
        let out = run_str(
            "select fieldA == 't' | sort countZ=n | cols -v fieldA",
            INPUT,
        )
        .unwrap();
        assert_eq!(out, "id,countZ\n3,0\n1,5\n4,9\n");
    }

    #[test]
    fn auto_vs_forced_sort_modes() {
        let input = "n\n10\n9\n100\n";
        // numeric: 9 < 10 < 100
        assert_eq!(run_str("sort n=n", input).unwrap(), "n\n9\n10\n100\n");
        // auto (default) detects an all-numeric column: same order, no =n.
        assert_eq!(run_str("sort n", input).unwrap(), "n\n9\n10\n100\n");
        // lexical, forced with =s (or a str() column): "10" < "100" < "9"
        assert_eq!(run_str("sort n=s", input).unwrap(), "n\n10\n100\n9\n");
        assert_eq!(
            run_str("add n = str(n) | sort n", input).unwrap(),
            "n\n10\n100\n9\n"
        );
        // A mixed column never aborts under auto: numbers first (numeric, a
        // blank reading as 0), then the rest lexically — while =n still
        // rejects the text cell.
        let mixed = "n\nx\n10\n\n9\n";
        assert_eq!(run_str("sort n", mixed).unwrap(), "n\n\n9\n10\nx\n");
        assert!(run_str("sort n=n", mixed).is_err());
    }

    #[test]
    fn external_sort_spilling_matches_in_memory() {
        let mut input = String::from("id,val\n");
        for i in 0..1000 {
            input.push_str(&format!("{i},{}\n", (i * 37) % 1000));
        }
        let script = "sort val=n id";
        let in_memory = run_str(script, &input).unwrap();
        let spilled = run_spilled(script, &input).unwrap();
        assert_eq!(in_memory, spilled);
        // Spot-check: smallest val (0) sorts first after the header.
        assert!(spilled.starts_with("id,val\n"));
        let first_data = spilled.lines().nth(1).unwrap();
        assert!(first_data.ends_with(",0"));
    }

    #[test]
    fn parallel_preserves_order_and_matches_serial() {
        // Many rows + a tiny chunk size forces multiple chunks across workers;
        // output must come back in input order regardless of thread count.
        let mut input = String::from("id,keep\n");
        for i in 0..5000 {
            input.push_str(&format!("{i},{}\n", i % 2));
        }
        let script = "select keep == '1'";
        let serial = run_with(script, &input, 1, 1_000_000).unwrap();
        let parallel = run_with(script, &input, 8, 64).unwrap();
        assert_eq!(serial, parallel);
        // Spot-check ordering: first data rows are 1, 3, 5, ...
        assert!(parallel.starts_with("id,keep\n1,1\n3,1\n5,1\n"));
    }

    #[test]
    fn a_parallel_stream_reports_the_first_bad_row() {
        let error_at_n4 = |input: &[u8]| {
            let err = run_with("select a < 0", input, 4, 1 << 20).unwrap_err();
            err.to_string()
        };
        let good = ["a,b\n", &"1,2\n".repeat(262_000)].concat();
        // `first` is near the end of the first 1 MiB chunk. A later chunk is
        // bad from its first row, so it fails before the first chunk is done.
        let head = [good.as_str(), "first,1\n"].concat();
        let later = "later,1\n".repeat(100_000);
        let input = [head.as_str(), &later].concat();
        assert_eq!(error_at_n4(input.as_bytes()), "non-numeric value 'first'");
        // Nor does the reader's error on a later chunk come first.
        let not_utf8 = ["1,2\n".repeat(1000).as_bytes(), b"\xc3(,1\n"].concat();
        let input = [head.as_bytes(), &not_utf8].concat();
        assert_eq!(error_at_n4(&input), "non-numeric value 'first'");
        // Without a bad row, the read error is the one reported.
        let input = [good.as_bytes(), &not_utf8].concat();
        assert!(error_at_n4(&input).starts_with("input is not valid UTF-8"));
    }

    #[test]
    fn a_parallel_stream_flushes_the_chunks_before_a_bad_one() {
        // The first 1 MiB chunk is all good rows and the next is bad from its
        // first row, so the writer usually meets the error in the pass that
        // writes the first.
        let good = ["a,b\n", &"1,2\n".repeat(262_143)].concat();
        let input = [good, "first,1\n".repeat(100_000)].concat();
        let mut out = io::BufWriter::with_capacity(4 << 20, Vec::new());
        let err = run_with_into("select a > 0", input, 4, 1 << 20, &mut out).unwrap_err();
        assert_eq!(err.to_string(), "non-numeric value 'first'");
        assert!(out.buffer().is_empty(), "{} bytes left", out.buffer().len());
        assert!(out.get_ref().len() > 1_000_000);
    }

    #[test]
    fn head_negative_keeps_all_but_last() {
        // INPUT has ids 1..4; `head -n -1` drops the last row.
        assert_eq!(
            run_str("head -n -1", INPUT).unwrap(),
            "id,fieldA,countZ\n1,t,5\n2,f,0\n3,t,0\n"
        );
        // Dropping more than present yields just the header.
        assert_eq!(run_str("head -n -9", INPUT).unwrap(), "id,fieldA,countZ\n");
    }

    #[test]
    fn uniq_dedups_keeping_first() {
        let input = "g,v\na,1\nb,2\na,3\na,1\nb,9\n";
        // Whole-row dedup keeps the first of each distinct row (a,1 appears twice).
        assert_eq!(run_str("uniq", input).unwrap(), "g,v\na,1\nb,2\na,3\nb,9\n");
        // By a key column: first row per distinct g.
        assert_eq!(run_str("uniq g", input).unwrap(), "g,v\na,1\nb,2\n");
    }

    #[test]
    fn tail_keeps_last_rows() {
        // INPUT has 4 data rows (ids 1..4); tail 2 keeps the last two.
        assert_eq!(
            run_str("tail 2", INPUT).unwrap(),
            "id,fieldA,countZ\n3,t,0\n4,t,9\n"
        );
        // Composes after a filter (fieldA == 't' -> ids 1,3,4; last one).
        assert_eq!(
            run_str("select fieldA == 't' | tail 1", INPUT).unwrap(),
            "id,fieldA,countZ\n4,t,9\n"
        );
        // Asking for more than present keeps them all.
        assert_eq!(run_str("tail 99", INPUT).unwrap(), INPUT);
    }

    #[test]
    fn a_window_with_nothing_to_admit_reads_no_input() {
        // `head 2 | tail +5` folds to skip 4, limit 0: done before it
        // reads, whatever the skip.
        assert!(Window::new(1 << 40, 0).done());
        assert!(!Window::new(1 << 40, 1).done());
        struct Unreadable;
        impl Read for Unreadable {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("the window read input")
            }
        }
        impl BufRead for Unreadable {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                panic!("the window read input")
            }
            fn consume(&mut self, _: usize) {}
        }
        let mut chain = RowChain {
            steps: vec![RowStep::Window(Window::new(4, 0))],
        };
        let mut rows: Vec<OwnedRow> = Vec::new();
        scan(&mut chain, 64, &mut Unreadable, &mut rows).unwrap();
        assert!(rows.is_empty());
    }

    #[test]
    fn sort_streams_a_trailing_window() {
        // A skip/head after the sort is a counter over the merge output, so the
        // external sort still applies; with a 1-byte budget every run spills.
        let run = |script: &str| {
            let mut plan = parse(script).unwrap();
            let mut reader = io::BufReader::new(INPUT.as_bytes());
            let header = read_header(&mut reader).unwrap();
            let out_header = plan.resolve(&header).unwrap();
            let opts = RunOpts {
                chunk_size: 16,
                threads: 4,
                temp_dir: std::env::temp_dir(),
                sort_buffer: 1,
                shard_bytes: DEFAULT_SHARD_BYTES,
            };
            let mut out = Vec::new();
            run(&plan, &out_header, &opts, &mut reader, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };
        // countZ desc: ids 4,1,2,3 (2 and 3 tie at 0, input order).
        assert_eq!(
            run("sort countZ=nr | tail +2 | head 2 | cols id"),
            "id\n1\n2\n"
        );
        assert_eq!(run("sort countZ=nr | head 1"), "id,fieldA,countZ\n4,t,9\n");
        assert_eq!(
            run("sort countZ=nr | select fieldA == 't' | tail +2 | cols id"),
            "id\n1\n3\n"
        );
        assert_eq!(run("sort countZ=nr | tail +9"), "id,fieldA,countZ\n");
        // A zero limit admits nothing.
        assert_eq!(run("sort countZ=nr | head 0"), "id,fieldA,countZ\n");
        assert_eq!(
            run("sort countZ=nr | tail +2 | head 0"),
            "id,fieldA,countZ\n"
        );
        // Any stages that pass rows on one at a time run over the merge.
        assert_eq!(run("sort countZ=nr | uniq fieldA | cols id"), "id\n4\n2\n");
        assert_eq!(
            run("sort countZ=nr | add n = rownum() | cols id,n"),
            "id,n\n4,1\n1,2\n2,3\n3,4\n"
        );
        assert_eq!(
            run("sort countZ=nr | uniq fieldA | head 1 | cols id"),
            "id\n4\n"
        );
    }

    #[test]
    fn tail_plus_n_skips_the_first_rows() {
        // `tail +3` prints from row 3 on (ids 3 and 4).
        assert_eq!(
            run_str("tail +3", INPUT).unwrap(),
            "id,fieldA,countZ\n3,t,0\n4,t,9\n"
        );
        // Counts rows reaching it, after a filter (fieldA == 't' -> ids 1,3,4).
        assert_eq!(
            run_str("select fieldA == 't' | tail +2", INPUT).unwrap(),
            "id,fieldA,countZ\n3,t,0\n4,t,9\n"
        );
        // Composes with head as a window, and with a filter after it.
        assert_eq!(
            run_str("tail +2 | head 2 | select countZ == 0", INPUT).unwrap(),
            "id,fieldA,countZ\n2,f,0\n3,t,0\n"
        );
        // Skipping everything leaves the header.
        assert_eq!(run_str("tail +99", INPUT).unwrap(), "id,fieldA,countZ\n");
        // A sort before it is honoured (skip happens after the sort).
        assert_eq!(
            run_str("sort countZ=nr | tail +3", INPUT).unwrap(),
            "id,fieldA,countZ\n2,f,0\n3,t,0\n"
        );
    }

    #[test]
    fn missing_column_is_an_error() {
        // Placed in the script, it is still an unknown column underneath.
        let e = run_str("cols nope", INPUT).unwrap_err();
        assert!(matches!(e.unplaced(), Error::Column { .. }), "{e:?}");
    }

    #[test]
    fn describe_shows_the_graph_options_that_were_set() {
        // An option left at its default says nothing, so a plain chart is one
        // short line.
        let plain = describe(&parse("graph hist countZ").unwrap());
        assert!(plain.contains("graph: hist [\"countZ\"]\n"), "{plain}");
        // Everything the script asked for shows, in one fixed order, so
        // --explain is the whole chart spec and not just its kind. The free
        // text — the title and the axis captions — is quoted, so one with
        // spaces reads back as one option.
        let mut plan = parse(
            "graph scatter id countZ -b 7 -W 40 -H 6 -s 1.5 -t 'z by row' -A -x 0:10 -y 1:9 -l \
             --xlabel 'row index' --ylabel z -S -r blue:red -c countZ",
        )
        .unwrap();
        let _ = plan.resolve(&["id".into(), "countZ".into()]);
        let d = describe(&plan);
        assert!(
            d.contains(
                "graph: scatter [\"id\", \"countZ\"] bins=7 w=40 h=6 scale=1.5 \
                 title=\"z by row\" ascii \
                 x=0:10 y=1:9 log xlabel=\"row index\" ylabel=\"z\" svg ramp=blue:red \
                 color_by=countZ\n"
            ),
            "{d}"
        );
        // `-D` is the other half of that pair.
        let d = describe(&parse("graph hist countZ -D").unwrap());
        assert!(d.contains("graph: hist [\"countZ\"] data\n"), "{d}");
    }

    #[test]
    fn describe_shows_the_table_options() {
        let d = |src: &str| describe(&parse(src).unwrap());
        assert!(d("fmt").contains("output: aligned, up to 6 decimals\n"));
        assert!(d("fmt -s -p 2").contains("output: aligned, striped, up to 2 decimals\n"));
        assert!(d("fmt -f").contains("output: aligned, every digit\n"));
        assert!(d("fmt -h").contains("output: aligned, up to 6 decimals, k/M/G/T/P/E suffixes\n"));
    }

    #[test]
    fn describe_annotates_compare_mode_and_affix() {
        // Two bare columns ordered with `>` auto-detect per row (:auto); a
        // numeric literal forces :num; `==` between bare columns stays :str;
        // affix renders with its operator.
        let mut plan =
            parse("select fieldA > id && countZ > 0 && fieldA == id && fieldA ^= 't'").unwrap();
        let _ = plan.resolve(&["id".into(), "fieldA".into(), "countZ".into()]);
        let d = describe(&plan);
        assert!(d.contains("(> fieldA[1] id[0] :auto)"), "{d}");
        assert!(d.contains("(> countZ[2] 0 :num)"), "{d}");
        assert!(d.contains("(== fieldA[1] id[0] :str)"), "{d}");
        assert!(d.contains("(^= fieldA[1] \"t\")"), "{d}");
    }

    #[test]
    fn describe_shows_header_names_for_positional_refs() {
        let mut plan =
            parse("add countZ = num(`3`) | select `2` > 0 | sort 2 | uniq 3 | agg count by 1")
                .unwrap();
        let _ = plan.resolve(&["id".into(), "fieldA".into(), "countZ".into()]);
        let d = describe(&plan);
        assert!(d.contains("add countZ[2] = (num countZ[2])"), "{d}");
        assert!(d.contains("(> fieldA[1] 0 :num)"), "{d}");
        assert!(d.contains("sort fieldA[1] auto"), "{d}");
        assert!(d.contains("uniq by [\"countZ\"]"), "{d}");
        assert!(d.contains("keys [\"id\"]"), "{d}");
    }

    #[test]
    fn describe_shows_modes_pinned_at_resolve_time() {
        // A str()/num()-typed column pins later keys and compares on it, and
        // the pin shows in the engine dump.
        let mut plan = parse(
            "add fieldA = str(fieldA) | add id = num(id) | sort fieldA id | select id == countZ",
        )
        .unwrap();
        let _ = plan.resolve(&["id".into(), "fieldA".into(), "countZ".into()]);
        let d = describe(&plan);
        assert!(d.contains("sort fieldA[1] lexical, id[0] numeric"), "{d}");
        assert!(d.contains("(== id[0] countZ[2] :num)"), "{d}");
        // A colour predicate resolves against the output types too.
        let mut plan = parse("add countZ = num(countZ) | color red countZ > id").unwrap();
        let _ = plan.resolve(&["id".into(), "countZ".into()]);
        let d = describe(&plan);
        assert!(d.contains("countZ[1] id[0] :num"), "{d}");
        // `add` can name its target by position; the dump shows the column.
        let mut plan = parse("add 2 = num(`2`)").unwrap();
        let _ = plan.resolve(&["id".into(), "qty".into()]);
        let d = describe(&plan);
        assert!(d.contains("add qty[1] = (num qty[1])"), "{d}");
        // The stats profile columns are typed, so a compare between two of
        // them is numeric, not auto.
        let mut plan = parse("stats | select count > empty").unwrap();
        let _ = plan.resolve(&["id".into(), "countZ".into()]);
        let d = describe(&plan);
        assert!(d.contains("(> count[1] empty[2] :num)"), "{d}");
    }

    #[test]
    fn stats_profiles_every_column() {
        let out = run_str("stats", INPUT).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "field,count,empty,min,max,sum,mean,stddev");
        assert_eq!(lines[1], "id,4,0,1,4,10,2.5,1.29099444873581");
        // text column: lexical min/max, numeric stats blank
        assert_eq!(lines[2], "fieldA,4,0,f,t,,,");
        assert_eq!(lines[3], "countZ,4,0,0,9,14,3.5,4.35889894354067");
    }

    #[test]
    fn stats_after_filter_streams_named_column() {
        // fieldA == 't' keeps countZ values 5,0,9 (streaming path with a pre-filter)
        let out = run_str("select fieldA == 't' | stats countZ", INPUT).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2); // header + countZ
        assert!(lines[1].starts_with("countZ,3,0,0,9,14,4.66666666666667,"));
    }

    #[test]
    fn stats_composes_with_sort_and_head() {
        // largest mean first: countZ(3.5) > id(2.5) > fieldA(blank => 0)
        let out = run_str("stats | sort mean=nr | head 1", INPUT).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[1].starts_with("countZ,"));
    }

    #[test]
    fn stats_sharded_matches_serial() {
        // A CSV with fractional numbers + text + empties, enough rows to split
        // into several shards. Profile it single-threaded (streaming path) and
        // multi-threaded (sharded path). Counts/min/max are order-independent and
        // must match exactly; floating sum/mean/stddev may differ by ~1 ULP (the
        // sharded reduce sums in a different order), so compare those within a
        // tiny relative tolerance.
        let mut csv = String::from("price,region\n");
        for i in 0..600 {
            let price = if i % 7 == 0 {
                String::new()
            } else {
                format!("{:.2}", (i % 250) as f64 * 1.13)
            };
            let region = ["EU", "US", "APAC"][i % 3];
            csv.push_str(&format!("{price},{region}\n"));
        }
        let path =
            std::env::temp_dir().join(format!("csvm-stats-shard-{}.csv", std::process::id()));
        std::fs::write(&path, &csv).unwrap();

        let run_threads =
            |threads: usize| run_file_with("stats", &path, threads, Progress::default());

        let serial = run_threads(1); // reader/streaming path
        let parallel = run_threads(8); // sharded path
        std::fs::remove_file(&path).ok();

        // Compare cell by cell: numbers within tolerance, text exactly. (The test
        // data has no quoted/comma cells, so a plain split is fine here.)
        let rows = |s: &str| -> Vec<Vec<String>> {
            s.lines()
                .map(|l| l.split(',').map(str::to_string).collect())
                .collect()
        };
        let (sr, pr) = (rows(&serial), rows(&parallel));
        assert_eq!(sr.len(), pr.len(), "row count differs");
        for (a, b) in sr.iter().zip(&pr) {
            assert_eq!(a.len(), b.len());
            for (x, y) in a.iter().zip(b) {
                match (x.parse::<f64>(), y.parse::<f64>()) {
                    (Ok(xv), Ok(yv)) => {
                        assert!(
                            (xv - yv).abs() <= 1e-9 * xv.abs().max(1.0),
                            "numeric cell differs: {x} vs {y}"
                        );
                    }
                    _ => assert_eq!(x, y, "text cell differs"),
                }
            }
        }
        assert!(serial.contains("\nprice,") && serial.contains("\nregion,"));
    }

    #[test]
    fn stats_after_sort_uses_in_memory_path() {
        // A blocking stage before stats falls back to the materializing path.
        let out = run_str("sort id=nr | stats id", INPUT).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[1], "id,4,0,1,4,10,2.5,1.29099444873581");
    }

    #[test]
    fn agg_count_by_key_in_first_seen_order() {
        // fieldA: 't' first (row 1), then 'f' (row 2). count = rows per group.
        let out = run_str("agg count by fieldA", INPUT).unwrap();
        assert_eq!(out, "fieldA,count\nt,3\nf,1\n");
    }

    #[test]
    fn agg_key_cell_past_the_row_end_groups_as_empty() {
        // Row `y` has no `v`: it groups with row `y,`, whose `v` is empty.
        let out = run_str("agg count by g,v", "g,v\nx,1\ny\nx,2\ny,\n").unwrap();
        assert_eq!(out, "g,v,count\nx,1,1\ny,,2\nx,2,1\n");
    }

    #[test]
    fn group_agg_numeric_reductions() {
        // 't' rows have countZ 5,0,9; 'f' has 0.
        let out = run_str(
            "agg sum(countZ),mean(countZ),min(countZ),max(countZ) by fieldA",
            INPUT,
        )
        .unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines[0],
            "fieldA,countZ_sum,countZ_mean,countZ_min,countZ_max"
        );
        assert_eq!(lines[1], "t,14,4.66666666666667,0,9");
        assert_eq!(lines[2], "f,0,0,0,0");
    }

    #[test]
    fn agg_global_with_no_keys_is_one_row() {
        let out = run_str("agg count, sum(countZ)", INPUT).unwrap();
        assert_eq!(out, "count,countZ_sum\n4,14\n");
    }

    #[test]
    fn agg_names_an_output_with_name_equals() {
        // `NAME=FN(col)` names the output column; the default stays col_fn.
        let out = run_str(
            "agg total=sum(countZ), n=count, mean(countZ) by fieldA",
            INPUT,
        )
        .unwrap();
        assert_eq!(
            out,
            "fieldA,total,n,countZ_mean\nt,14,3,4.66666666666667\nf,0,1,0\n"
        );
        // A given name survives a positional column spec too.
        let out = run_str("agg total=sum(3) by fieldA", INPUT).unwrap();
        assert_eq!(out, "fieldA,total\nt,14\nf,0\n");
        // Two aggregates (or a key and an aggregate) may not share a name.
        let err = run_str("agg a=sum(countZ), a=count by fieldA", INPUT).unwrap_err();
        assert!(err.to_string().contains("`a` is given twice"), "{err}");
        let err = run_str("agg fieldA=count by fieldA", INPUT).unwrap_err();
        assert!(err.to_string().contains("given twice"), "{err}");
    }

    #[test]
    fn describe_shows_resolved_aggregate_names() {
        let mut plan = parse("agg total=sum(3), count by 2").unwrap();
        plan.resolve(&["id".into(), "fieldA".into(), "countZ".into()])
            .unwrap();
        let d = describe(&plan);
        assert!(d.contains("keys [\"fieldA\"]"), "{d}");
        assert!(
            d.contains("[\"total=sum(countZ)\", \"count=count\"]"),
            "{d}"
        );
    }

    #[test]
    fn agg_by_clause_supplies_keys() {
        let out = run_str("agg sum(countZ) by fieldA", INPUT).unwrap();
        assert_eq!(out, "fieldA,countZ_sum\nt,14\nf,0\n");
    }

    #[test]
    fn agg_sum_of_text_column_is_blank() {
        // fieldA is text, so sum/mean are blank, but min/max stay lexical.
        let out = run_str("agg sum(fieldA),min(fieldA) by id", INPUT).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "id,fieldA_sum,fieldA_min");
        assert_eq!(lines[1], "1,,t");
    }

    #[test]
    fn count_rows_differs_from_count_of_column() {
        // A bare count counts rows; count(col) counts non-empty cells.
        let input = "g,v\nx,1\nx,\nx,3\n";
        let out = run_str("agg count, count(v) by g", input).unwrap();
        assert_eq!(out, "g,count,v_count\nx,3,2\n");
    }

    #[test]
    fn count_distinct_counts_unique_non_empty_cells() {
        // Empty cells are skipped (like count(col)); repeats count once.
        let input = "g,v\nx,1\nx,\nx,3\nx,1\ny,1\n";
        let out = run_str("agg count_distinct(v), count(v) by g", input).unwrap();
        assert_eq!(out, "g,v_count_distinct,v_count\nx,2,3\ny,1,1\n");
        // A group of only empties has no distinct value.
        let out = run_str("agg n=count_distinct(v) by g", "g,v\nx,\n").unwrap();
        assert_eq!(out, "g,n\nx,0\n");
    }

    #[test]
    fn count_distinct_keys_a_number_by_its_output_text() {
        // A typed number's identity is its output text, as it is for a `by`
        // key and for `uniq`: `1` and `1.0` are one value, and so are two
        // values that agree to 15 significant digits. As text they stay
        // apart.
        let input = "g,v\nx,1\nx,1.0\nx,1.0000000000000021\nx,1.0000000000000019\nx,2\n";
        let out = run_str("agg count_distinct(v) by g", input).unwrap();
        assert_eq!(out, "g,v_count_distinct\nx,5\n");
        let out = run_str("add v = num(v) | agg count_distinct(v) by g", input).unwrap();
        assert_eq!(out, "g,v_count_distinct\nx,2\n");
        let out = run_str("add v = num(v) | agg count by v | agg count", input).unwrap();
        assert_eq!(out, "count\n2\n");
        // A big value keeps its six decimals, so microseconds stay apart.
        let input = "g,v\nx,1727136000.123456\nx,1727136000.123461\n";
        let out = run_str("add v = num(v) | agg count_distinct(v) by g", input).unwrap();
        assert_eq!(out, "g,v_count_distinct\nx,2\n");
    }

    #[test]
    fn group_composes_with_sort_and_fmt() {
        let out = run_str("agg sum(countZ) by fieldA | sort countZ_sum=nr", INPUT).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        // f,0 sorts after t,14 when descending by the aggregate.
        assert_eq!(lines[1], "t,14");
        assert_eq!(lines[2], "f,0");
    }

    #[test]
    fn over_shards_folds_in_file_order_and_turns_a_panic_into_an_error() {
        let path =
            std::env::temp_dir().join(format!("csvm-over-shards-{}.csv", std::process::id()));
        let text: String = (0..100).map(|i| format!("{i}\n")).collect();
        std::fs::write(&path, &text).unwrap();
        let input = InputFile {
            path: &path,
            data_start: 0,
            len: text.len() as u64,
        };
        // More shards than workers, so each worker takes several.
        let mut starts = Vec::new();
        over_shards(
            input,
            3,
            10,
            |start, _| Ok(start),
            |start| {
                starts.push(start);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(starts.len(), 10);
        assert!(starts.is_sorted(), "{starts:?}");
        // A shard that panics ends the run with an error, not a hang.
        let err = over_shards(
            input,
            3,
            10,
            |start, _| if start > 0 { panic!("shard") } else { Ok(()) },
            |()| Ok(()),
        );
        assert!(
            err.as_ref()
                .is_err_and(|e| e.to_string().contains("panicked")),
            "{err:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn sharded_sums_do_not_depend_on_the_thread_count() {
        // Sums whose last digits depend on the order they are added in: the
        // shards follow the file's size, so every `-n` adds them the same.
        let mut csv = String::from("v,k\n");
        for i in 0..3000u32 {
            let v = f64::from(i).sqrt() * 1e6 + 0.1;
            csv.push_str(&format!("{v},{}\n", i % 5));
        }
        let path = std::env::temp_dir().join(format!("csvm-shard-sums-{}.csv", std::process::id()));
        std::fs::write(&path, &csv).unwrap();
        for script in ["stats v", "agg sum(v),mean(v),stddev(v) by k"] {
            let serial = run_file_with(script, &path, 1, Progress::default());
            for threads in [2, 3, 8] {
                let parallel = run_file_with(script, &path, threads, Progress::default());
                assert_eq!(parallel, serial, "{script} -n {threads}");
                // A stateful statement after them does not change that.
                let after = format!("{script} | add r = rownum() | cols -v r");
                let parallel = run_file_with(&after, &path, threads, Progress::default());
                assert_eq!(parallel, serial, "{after} -n {threads}");
            }
        }
        // One before them sees every row in order.
        for threads in [1, 3] {
            let out = run_file_with(
                "add r = rownum() | stats r",
                &path,
                threads,
                Progress::default(),
            );
            assert!(out.contains("r,3000,0,1,3000,"), "{out}");
            let script = "add r = rownum() | agg max(r) by k";
            let out = run_file_with(script, &path, threads, Progress::default());
            assert!(out.ends_with("4,3000\n"), "{out}");
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_bad_row_in_a_shard_fails_the_run_with_the_first_one() {
        let mut csv = String::from("x,k\n");
        for i in 0..3000 {
            let x = match i {
                100 => "A".to_string(),
                2500 => "C".to_string(),
                _ => i.to_string(),
            };
            csv.push_str(&format!("{x},{}\n", i % 5));
        }
        let path = std::env::temp_dir().join(format!("csvm-bad-row-{}.csv", std::process::id()));
        std::fs::write(&path, &csv).unwrap();
        for script in [
            "add y = x + 1",
            "select x > 5 | stats",
            "add y = x * 2 | agg count(y) by k",
        ] {
            for threads in [1, 2, 8] {
                let err = try_run_file_with(script, &path, threads, Progress::default());
                assert!(
                    err.as_ref().is_err_and(|e| e.to_string().contains("'A'")),
                    "{script} -n {threads}: {err:?}"
                );
            }
        }
        std::fs::remove_file(&path).ok();
    }

    /// The output of `script` run over the file at `path` with `threads`
    /// workers, counting what it reads into `progress`.
    fn run_file_with(script: &str, path: &Path, threads: usize, progress: Progress) -> String {
        try_run_file_with(script, path, threads, progress).unwrap()
    }

    /// [`run_file_with`], keeping its error.
    fn try_run_file_with(
        script: &str,
        path: &Path,
        threads: usize,
        progress: Progress,
    ) -> Result<String, Error> {
        let mut plan = parse(script)?;
        prepare_joins(&mut plan)?;
        let (header, data_start, file_len) = read_header_from_path(path)?;
        let out_header = plan.resolve(&header)?;
        let opts = RunOpts {
            chunk_size: 256,
            threads,
            temp_dir: std::env::temp_dir(),
            sort_buffer: crate::sort::DEFAULT_BUDGET_BYTES,
            shard_bytes: 64, // many shards, even for a small file
        };
        let mut out = Vec::new();
        run_file(
            &plan,
            &out_header,
            &opts,
            InputFile {
                path,
                data_start,
                len: file_len,
            },
            &progress,
            &mut out,
        )?;
        Ok(String::from_utf8(out).unwrap())
    }

    /// The bytes a run of `script` over the file at `path` with `threads`
    /// workers counts, and the bytes of data the file holds.
    fn counted(script: &str, path: &Path, threads: usize) -> (u64, u64) {
        let progress = Progress::counting();
        run_file_with(script, path, threads, progress.clone());
        let (_, data_start, file_len) = read_header_from_path(path).unwrap();
        (progress.get(), file_len - data_start)
    }

    #[test]
    fn a_file_run_counts_its_input_once_and_nothing_else() {
        let dir = std::env::temp_dir();
        let left = dir.join(format!("csvm-count-left-{}.csv", std::process::id()));
        let right = dir.join(format!("csvm-count-right-{}.csv", std::process::id()));
        let mut csv = String::from("k,v\n");
        for i in 0..500 {
            csv.push_str(&format!("{},{i}\n", i % 7));
        }
        std::fs::write(&left, &csv).unwrap();
        std::fs::write(&right, "k,w\n1,x\n2,y\n").unwrap();
        // A join's right file is not the input the progress is a share of.
        let join = format!("join {} on k", right.display());
        for script in ["select v > 3", "sort v=nr", join.as_str()] {
            let (read, total) = counted(script, &left, 1);
            assert_eq!(read, total, "{script}");
        }
        std::fs::remove_file(&left).ok();
        std::fs::remove_file(&right).ok();
    }

    #[test]
    fn a_sharded_run_counts_every_shard() {
        let path =
            std::env::temp_dir().join(format!("csvm-count-shards-{}.csv", std::process::id()));
        let mut csv = String::from("k,v\n");
        for i in 0..2000 {
            csv.push_str(&format!("{},{i}\n", i % 7));
        }
        std::fs::write(&path, &csv).unwrap();
        for script in ["select v > 3", "stats v", "agg count by k"] {
            let (read, total) = counted(script, &path, 4);
            assert_eq!(read, total, "{script}");
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn group_sharded_matches_serial() {
        // A CSV with several keys, fractional values, text and empties, enough
        // rows to split into several shards. Group it single-threaded (streaming
        // path) and multi-threaded (sharded path). Counts/min/max are
        // order-independent and must match exactly; floating sum/mean/stddev may
        // differ by ~1 ULP (the sharded reduce sums in a different order), so
        // compare those within a tiny relative tolerance. First-seen group order
        // (EU, US, APAC — the order keys first appear in the file) must match.
        // Prices repeat within a group across shards, so the distinct count is
        // a real union (and well below the non-empty count).
        let mut csv = String::from("region,price\n");
        for i in 0..900 {
            let region = ["EU", "US", "APAC"][i % 3];
            let price = if i % 11 == 0 {
                String::new()
            } else {
                format!("{:.2}", (i % 37) as f64 * 0.97)
            };
            csv.push_str(&format!("{region},{price}\n"));
        }
        let path =
            std::env::temp_dir().join(format!("csvm-group-shard-{}.csv", std::process::id()));
        std::fs::write(&path, &csv).unwrap();

        let run_threads = |threads: usize| {
            run_file_with(
                "agg count, count_distinct(price), sum(price), mean(price), min(price), max(price), stddev(price) by region",
                &path,
                threads,
                Progress::default(),
            )
        };

        let serial = run_threads(1); // streaming reader path
        let parallel = run_threads(8); // sharded path
        std::fs::remove_file(&path).ok();

        let rows = |s: &str| -> Vec<Vec<String>> {
            s.lines()
                .map(|l| l.split(',').map(str::to_string).collect())
                .collect()
        };
        let (sr, pr) = (rows(&serial), rows(&parallel));
        assert_eq!(sr.len(), pr.len(), "row count differs");
        for (a, b) in sr.iter().zip(&pr) {
            assert_eq!(a.len(), b.len());
            for (x, y) in a.iter().zip(b) {
                match (x.parse::<f64>(), y.parse::<f64>()) {
                    (Ok(xv), Ok(yv)) => assert!(
                        (xv - yv).abs() <= 1e-9 * xv.abs().max(1.0),
                        "numeric cell differs: {x} vs {y}"
                    ),
                    _ => assert_eq!(x, y, "text cell differs"),
                }
            }
        }
        // First-seen key order is preserved across the shard merge.
        assert_eq!(sr[1][0], "EU");
        assert_eq!(sr[2][0], "US");
        assert_eq!(sr[3][0], "APAC");
        // 300 rows per region, 37 distinct prices.
        assert_eq!(&sr[1][1..3], ["300", "37"]);
    }

    #[test]
    fn graph_hist_renders_chart_from_a_column() {
        // countZ is 5,0,0,9 over 4 rows; a histogram bins those values.
        let out = render_str("graph hist countZ --bins 2", INPUT, false);
        assert!(out.starts_with("countZ\n"), "{out}");
        assert!(out.contains("n=4"));
        assert!(out.contains("min=0"));
        assert!(out.contains("max=9"));
        assert!(out.contains("bins=2"));
        assert!(out.contains('█')); // something was drawn
    }

    #[test]
    fn graph_width_flag_narrows_the_chart_and_terminal_width_widens_it() {
        let narrow = render_str("graph hist countZ --bins 2 -W 30", INPUT, false);
        let wide = render_str_term("graph hist countZ --bins 2", INPUT, false, Some(160));
        let longest = |s: &str| s.lines().map(|l| l.chars().count()).max().unwrap_or(0);
        assert!(longest(&narrow) <= 30, "{narrow}");
        assert!(longest(&wide) > 80, "{wide}");
        assert!(parse("graph hist a -W 0").is_err());
        assert!(parse("graph hist a --height 3").is_ok());
    }

    #[test]
    fn graph_hist_composes_after_a_filter() {
        // Only fieldA == 't' rows reach the graph: countZ 5,0,9.
        let out = render_str("select fieldA == 't' | graph hist countZ", INPUT, false);
        assert!(out.contains("n=3"), "{out}");
    }

    #[test]
    fn graph_hist_reports_non_numeric_cells() {
        // fieldA is text, so every value is skipped and nothing is plotted.
        let out = render_str("graph hist fieldA", INPUT, false);
        assert!(out.contains("no numeric values to plot"), "{out}");
        assert!(out.contains("skipped 4 non-numeric"), "{out}");
    }

    #[test]
    fn graph_title_overrides_the_column_name() {
        let out = render_str("graph hist countZ --title Counts", INPUT, false);
        assert!(out.starts_with("Counts\n"), "{out}");
    }

    #[test]
    fn graph_axis_labels_print_under_the_title_and_under_the_ticks() {
        let out = render_str(
            "graph scatter id countZ --xlabel row --ylabel z",
            INPUT,
            false,
        );
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[1].trim(), "z", "{out}");
        let tick_row = lines.iter().position(|l| l.contains('└')).unwrap();
        assert!(lines[tick_row + 2].trim() == "row", "{out}");
        let svg = render_str("graph hist countZ --xlabel v --ylabel n -S", INPUT, false);
        assert!(
            svg.contains(">v</text>") && svg.contains(">n</text>"),
            "{svg}"
        );
    }

    #[test]
    fn graph_bar_draws_one_bar_per_row_after_group() {
        // group fieldA: t (3 rows), f (1 row); bar the counts.
        let out = render_str("agg count by fieldA | graph bar fieldA count", INPUT, false);
        // Title defaults to the value column.
        assert!(out.starts_with("count\n"), "{out}");
        assert!(out.contains("t │"), "{out}");
        assert!(out.contains("f │"), "{out}");
        assert!(out.contains("bars=2"), "{out}");
    }

    #[test]
    fn graph_bar_data_is_never_capped() {
        // The drawn chart caps the labels at MAX_BARS (one terminal line each),
        // but `--data` is a CSV of the whole column, not a picture, so it keeps
        // every row: a header plus one line per label.
        let mut input = String::from("k,v\n");
        for i in 0..60 {
            input.push_str(&format!("k{i},{i}\n"));
        }
        let data = render_str("graph bar k v -D", &input, false);
        assert_eq!(data.lines().count(), 61, "{data}");
        assert!(data.contains("\nk59,59\n"), "{data}");
        // The drawn chart still says what it left out.
        let out = render_str("graph bar k v", &input, false);
        assert!(
            out.contains("bars=50") && out.contains("+10 more not shown"),
            "{out}"
        );
    }

    #[test]
    fn graph_bar_groups_several_value_columns_with_a_legend() {
        // countA is countZ + id: 6, 2, 3, 13 beside countZ's 5, 0, 0, 9.
        let script = "add countA = countZ + id | graph bar fieldA countA,countZ";
        let out = render_str(script, INPUT, true);
        // 4 labels x 2 series = 8 bar rows; the label prints once per group.
        assert_eq!(out.matches('│').count(), 8, "{out}");
        assert_eq!(out.matches("t │").count(), 3, "{out}");
        assert!(
            out.contains("● countA") && out.contains("● countZ"),
            "{out}"
        );
        assert!(out.contains("bars=4"), "{out}");
        let data = render_str(&format!("{script} -D"), INPUT, false);
        assert!(data.starts_with("fieldA,countA,countZ\nt,6,5\n"), "{data}");
        let svg = render_str(&format!("{script} -S"), INPUT, false);
        assert_eq!(svg.matches("<rect").count(), 1 + 8, "{svg}");
    }

    #[test]
    fn graph_ranges_clip_and_report() {
        // countZ is 5,0,0,9: an x range of 0:6 on hist drops the 9.
        let out = render_str("graph hist countZ -b 2 -x 0:6", INPUT, false);
        assert!(
            out.contains("n=3") && out.contains("clipped 1 out of range"),
            "{out}"
        );
        // A y range on scatter drops the point at 9.
        let out = render_str("graph scatter id countZ -y 0:6", INPUT, false);
        assert!(
            out.contains("points=3") && out.contains("clipped 1 out of range"),
            "{out}"
        );
        // A bar past the axis range clamps to the edge but still prints its value.
        let out = render_str(
            "agg count by fieldA | graph bar fieldA count -y 0:2",
            INPUT,
            false,
        );
        assert!(out.contains(" 3\n"), "{out}");
        assert!(!out.contains("clipped"), "{out}");
    }

    #[test]
    fn graph_ranges_set_the_axis_not_just_a_filter() {
        // A range wider than the data widens the axis: the bins span 0..100.
        let out = render_str("graph hist countZ -b 4 -x 0:100", INPUT, false);
        assert!(out.contains("min=0") && out.contains("max=100"), "{out}");
        // The scatter canvas spans the range, so the gutter reads 100.
        let out = render_str("graph scatter id countZ -y 0:100", INPUT, false);
        assert!(out.contains("100"), "{out}");
        // The spark levels scale to the range, so every cell drops low; the
        // summary still reports the data's own min and max.
        let plain = render_str("graph spark countZ", INPUT, false);
        let ranged = render_str("graph spark countZ -y 0:100", INPUT, false);
        assert!(plain.contains('█'), "{plain}");
        assert!(!ranged.contains('█'), "{ranged}");
        assert!(
            ranged.contains("min=0") && ranged.contains("max=9"),
            "{ranged}"
        );
        // A category axis labels its ends from the rows that survived the clip.
        let cats = "k,v\na,1\nb,2\nc,3\n";
        let out = render_str("graph scatter k v -x 0:2", cats, false);
        assert!(out.contains("points=2"), "{out}");
        let lines: Vec<&str> = out.lines().collect();
        let summary = lines.iter().position(|l| l.starts_with("points=")).unwrap();
        let labels = lines[summary - 1];
        assert!(labels.trim_end().ends_with('b'), "{out}");
        assert!(!labels.contains('c'), "{out}");
    }

    #[test]
    fn graph_log_scales_the_value_axis_and_labels_real_values() {
        // spark: values 5,0,0,9 -> the zeros are not positive under log.
        let out = render_str("graph spark countZ -l", INPUT, false);
        assert!(out.contains("min=5") && out.contains("max=9"), "{out}");
        assert!(out.contains("dropped 2 non-positive"), "{out}");
        // scatter: gutter shows real values.
        let out = render_str("graph scatter id countZ --log", INPUT, false);
        assert!(out.contains("9 \u{2524}") || out.contains("9 |"), "{out}");
        assert!(out.contains("points=2"), "{out}");
        // hist: bars shrink on log but counts print raw.
        let lin = render_str("graph hist countZ -b 3", INPUT, false);
        let log = render_str("graph hist countZ -b 3 -l", INPUT, false);
        assert!(lin.contains(" 2\n") && log.contains(" 2\n"), "{log}");
        assert_ne!(lin, log);
    }

    #[test]
    fn graph_bar_log_draws_only_the_values_a_log_axis_can_place() {
        // 0.5 is below the log baseline (a value of 1), so the axis runs from
        // log10(0.5) to log10(100) and a bar can fall on either side of it —
        // which is what makes a wrongly placed 0 or -5 show up as a bar here.
        let input = "k,v\na,100\nb,0.5\nc,0\nd,-5\n";
        let out = render_str("graph bar k v -l -W 40", input, false);
        let line = |suffix: &str| {
            out.lines()
                .find(|l| l.ends_with(suffix))
                .unwrap_or_else(|| panic!("no line ends with `{suffix}`: {out}"))
        };
        // Either side of the baseline bars; a zero or negative value has no
        // log, so it prints its real value with no bar at all.
        assert!(line(" 100").contains('\u{2588}'), "{out}");
        assert!(line(" 0.5").contains('\u{2588}'), "{out}");
        assert!(!line(" 0").contains('\u{2588}'), "{out}");
        assert!(!line(" -5").contains('\u{2588}'), "{out}");
        // The rows are still there — a bar chart drops nothing.
        assert!(out.contains("bars=4") && !out.contains("dropped"), "{out}");
    }

    #[test]
    fn graph_ramp_paints_bars_by_value_when_colour_is_on() {
        let plain = render_str("graph hist countZ -b 2 -r blue:red", INPUT, false);
        assert!(!plain.contains("\x1b["), "{plain}");
        let painted = render_str("graph hist countZ -b 2 -r blue:red", INPUT, true);
        assert!(painted.contains("\x1b[38;2;"), "{painted}");
        let bars = render_str(
            "agg count by fieldA | graph bar fieldA count --ramp green:red",
            INPUT,
            true,
        );
        assert!(bars.contains("\x1b[38;2;"), "{bars}");
        let spark = render_str("graph spark countZ -r green:red", INPUT, true);
        assert!(spark.contains("\x1b[38;2;"), "{spark}");
        assert!(parse("graph hist a -r nope").is_err());
    }

    #[test]
    fn graph_scatter_ramps_by_density_or_by_a_column() {
        let dense = render_str("graph scatter id countZ -r blue:red", INPUT, true);
        assert!(dense.contains("\x1b[38;2;"), "{dense}");
        let by = render_str(
            "add countA = countZ + id | graph scatter id countZ -c countA -r blue:red",
            INPUT,
            true,
        );
        assert!(by.contains("\x1b[38;2;"), "{by}");
        let svg = render_str(
            "add countA = countZ + id | graph scatter id countZ -c countA -r blue:red -S",
            INPUT,
            false,
        );
        assert!(svg.matches("<circle").count() == 4, "{svg}");
        assert!(
            svg.contains("fill=\"#0000ee\"") || svg.contains("fill=\"#cd0000\""),
            "{svg}"
        );
        // `-c` alone colours too: it implies the default ramp.
        let bare = render_str(
            "add countA = countZ + id | graph scatter id countZ -c countA",
            INPUT,
            true,
        );
        assert!(bare.contains("\x1b[38;2;"), "{bare}");
        // An unknown colour-by column fails at resolve.
        let mut plan = parse("graph scatter id countZ -c nope").unwrap();
        assert!(plan.resolve(&["id".into(), "countZ".into()]).is_err());
    }

    #[test]
    fn graph_color_by_counts_the_colour_cells_of_the_plotted_points() {
        // The count is about the chart, so it is taken once the range has
        // thrown rows away: only x=3 is plotted, and only its colour cell
        // ("w") was unreadable — the "5" and "q" rows were never drawn.
        let input = "x,y,c\n1,1,5\n2,2,q\n3,3,w\n";
        let out = render_str("graph scatter x y -c c -x 3:4", input, false);
        assert!(out.contains("points=1"), "{out}");
        assert!(out.contains("(1 non-numeric colour cells)"), "{out}");
        // A log axis drops rows the same way, and the count follows it too:
        // only y=3 survives, with a readable colour.
        let input = "x,y,c\n1,0,q\n2,3,7\n";
        let out = render_str("graph scatter x y -c c -l", input, false);
        assert!(!out.contains("colour cells"), "{out}");
    }

    #[test]
    fn graph_color_by_without_numbers_is_loud_not_a_density_chart() {
        // fieldA is all text, so no point gets a colour — but the chart stays a
        // colour-by chart (it must not quietly ramp by density instead), and
        // says how many colour cells it could not read.
        let out = render_str("graph scatter id countZ -c fieldA -r blue:red", INPUT, true);
        assert!(!out.contains("\x1b[38;2;"), "{out}");
        assert!(out.contains("(4 non-numeric colour cells)"), "{out}");
        // The SVG agrees: plain series-coloured points, and the same note.
        let svg = render_str(
            "graph scatter id countZ -c fieldA -r blue:red -S",
            INPUT,
            false,
        );
        assert_eq!(svg.matches("fill=\"#4fc3f7\"").count(), 4, "{svg}");
        assert!(svg.contains("4 non-numeric colour cells"), "{svg}");
    }

    #[test]
    fn graph_spark_is_a_single_line() {
        let out = render_str("graph spark countZ", INPUT, false);
        assert!(out.starts_with("countZ\n"), "{out}");
        assert!(out.contains("min=0") && out.contains("max=9"), "{out}");
    }

    #[test]
    fn graph_scatter_plots_xy_on_a_braille_frame() {
        let out = render_str("graph scatter id countZ", INPUT, false);
        assert!(out.starts_with("countZ vs id\n"), "{out}");
        assert!(out.contains('┤') && out.contains('└'), "{out}");
        assert!(out.contains("points=4"), "{out}");
    }

    #[test]
    fn graph_ascii_mode_draws_with_ascii_only() {
        for script in [
            "graph hist countZ -A",
            "graph spark countZ --ascii",
            "graph scatter id countZ -A",
            "graph line id countZ -A",
            "agg count by fieldA | graph bar fieldA count -A",
        ] {
            let out = render_str(script, INPUT, false);
            assert!(out.is_ascii(), "{script}: {out}");
            assert!(out.contains('#') || out.contains('*'), "{script}: {out}");
        }
        // Multi-series with colour on draws a legend marker too; it must stay
        // ASCII, not fall back to the Unicode `●`.
        let out = render_str("graph line id fieldA,countZ -A", INPUT, true);
        assert!(out.is_ascii(), "{out}");
    }

    #[test]
    fn graph_svg_emits_an_svg_document() {
        let out = render_str("graph hist countZ --bins 3 --svg", INPUT, false);
        assert!(out.starts_with("<svg"), "{out}");
        assert!(out.trim_end().ends_with("</svg>"));
        assert!(out.contains("<rect")); // bars
        // --svg short-circuits the terminal renderer (no block glyphs).
        assert!(!out.contains('█'));
    }

    #[test]
    fn graph_svg_reports_skipped_and_stays_svg_with_no_data() {
        // fieldA is all text: every value skipped, but the output is still SVG
        // (not a plain-text diagnostic) and reports the dropped count.
        let out = render_str("graph hist fieldA --svg", INPUT, false);
        assert!(out.starts_with("<svg"), "{out}");
        assert!(out.trim_end().ends_with("</svg>"), "{out}");
        assert!(out.contains("skipped 4 non-numeric"), "{out}");
    }

    #[test]
    fn graph_data_emits_csv_instead_of_a_picture() {
        // countZ is 5,0,0,9 over [0,9]: 0,0 fall in [0,4.5) and 5,9 in [4.5,9].
        let out = render_str("graph hist countZ -b 2 -D", INPUT, false);
        assert_eq!(out, "bin_lo,bin_hi,count\n0,4.5,2\n4.5,9,2\n");
        let out = render_str("graph scatter id countZ --data", INPUT, false);
        assert_eq!(out, "id,countZ\n1,5\n2,0\n3,0\n4,9\n");
        assert!(parse("graph hist a -D -S").is_err());
    }

    #[test]
    fn graph_data_bins_an_axis_too_wide_to_subtract() {
        // -1e308 to 1e308 is a span an f64 cannot hold: worked out as
        // `hi - lo` it is infinity, which put every value in bin 0 and printed
        // every edge as NaN or inf. The bins divide the axis all the same.
        let out = render_str("graph hist v -b 4 -D", "v\n-1e308\n0\n1e308\n", false);
        let rows: Vec<Vec<f64>> = out
            .lines()
            .skip(1)
            .map(|l| l.split(',').map(|c| c.parse::<f64>().unwrap()).collect())
            .collect();
        assert_eq!(rows.len(), 4, "{out}");
        assert!(rows.iter().flatten().all(|v| v.is_finite()), "{out}");
        assert_eq!(
            rows.iter().map(|r| r[2]).collect::<Vec<f64>>(),
            [1.0, 0.0, 1.0, 1.0],
            "{out}"
        );
        // The first bin starts where the values do, the third at the midpoint,
        // and the last ends at the top.
        assert_eq!((rows[0][0], rows[2][0], rows[3][1]), (-1e308, 0.0, 1e308));
    }

    #[test]
    fn graph_data_and_svg_do_not_follow_the_terminal() {
        // A spark's bucket count is its chart's width, and a chart drawn in the
        // terminal is as wide as the terminal. `-D` and `-S` are output, not a
        // picture in this window, so they size the same wherever they run.
        // The series has to be longer than the chart for the width to show at
        // all: a short one passes through as it is whatever the width says.
        let mut long = String::from("v\n");
        for i in 0..200 {
            long.push_str(&format!("{i}\n"));
        }
        // The default 80 columns, not the 200 the terminal claims.
        let data = |term| render_str_term("graph spark v -D", &long, false, term);
        assert_eq!(
            data(Some(200)).lines().count(),
            1 + 80,
            "{}",
            data(Some(200))
        );
        assert_eq!(data(Some(200)), data(None));
        let svg = |term| render_str_term("graph spark v -S", &long, false, term);
        // One polyline point per bucket, again 80 of them.
        let points = |s: &str| {
            s.split("points=\"")
                .nth(1)
                .and_then(|t| t.split('"').next())
                .map(|t| t.split_whitespace().count())
                .unwrap_or(0)
        };
        assert_eq!(points(&svg(Some(200))), 80, "{}", svg(Some(200)));
        assert_eq!(svg(Some(200)), svg(None));
        // `-W` still pins the bucket count, terminal or no terminal.
        let mut long = String::from("v\n");
        for i in 0..40 {
            long.push_str(&format!("{i}\n"));
        }
        let pinned = render_str_term("graph spark v -D -W 20", &long, false, Some(200));
        assert_eq!(pinned.lines().count(), 1 + 20, "{pinned}");
    }

    #[test]
    fn graph_data_keeps_real_values_under_a_log_axis() {
        // The log axis is a way of drawing, not a change to the data: --data
        // writes the numbers that reached the sink, big ones exactly.
        let input = "v\n10\n100\n5000000000\n";
        let out = render_str("graph spark v -l -D", input, false);
        assert_eq!(out, "bucket,v\n1,10\n2,100\n3,5000000000\n");
        let out = render_str(
            "graph scatter i v --log --data",
            "i,v\n1,5000000000\n",
            false,
        );
        assert_eq!(out, "i,v\n1,5000000000\n");
    }

    #[test]
    fn graph_xy_falls_back_to_row_index_for_non_numeric_x() {
        // fieldA (x) is text, so x plots against the 1-based row order; countZ
        // (5,0,0,9) all chart. The fallback flags even spacing and the axis
        // shows the real first/last x values (fieldA is t,f,t,t → "t" … "t").
        let out = render_str("graph line fieldA countZ", INPUT, false);
        assert!(out.contains("even row spacing"), "{out}");
        assert!(out.contains("points=4"), "{out}");
        // Axis ends are the real x cells, not synthetic 1/4 indices.
        let axis = out.lines().rev().nth(1).unwrap_or("");
        assert!(axis.trim_start().starts_with('t'), "{out}");
    }

    #[test]
    fn graph_xy_uses_a_true_time_axis_for_timestamps() {
        // A string timestamp x is parsed to epoch: real spacing (no even-row
        // caveat). All three points are the same day, so the axis shows just
        // HH:MM:SS (the date is dropped).
        let input = "t,v\n2024-01-01T00:00:00Z,1\n2024-01-01T01:00:00Z,5\n2024-01-01T02:00:00Z,3\n";
        let out = render_str("graph line t v", input, false);
        assert!(out.contains("points=3"), "{out}");
        assert!(!out.contains("even row spacing"), "{out}"); // true axis, not fallback
        assert!(
            out.contains("00:00:00") && out.contains("02:00:00"),
            "{out}"
        );
        assert!(
            !out.contains("2024-01-01 0"),
            "date should be dropped same-day: {out}"
        );
    }

    #[test]
    fn graph_xy_keeps_the_date_across_multiple_days() {
        let input = "t,v\n2024-01-01T00:00:00Z,1\n2024-01-03T00:00:00Z,5\n";
        let out = render_str("graph line t v", input, false);
        assert!(
            out.contains("2024-01-01") && out.contains("2024-01-03"),
            "{out}"
        );
    }

    #[test]
    fn graph_xy_partial_numeric_x_stays_strict() {
        // id is fully numeric, so no fallback and no rows dropped.
        let out = render_str("graph scatter id countZ", INPUT, false);
        assert!(!out.contains("row order"), "{out}");
        assert!(out.contains("points=4"), "{out}");
    }

    #[test]
    fn graph_line_multi_series_is_coloured_with_a_legend() {
        let out = render_str("graph line id fieldA,countZ", INPUT, true);
        // fieldA is text ⇒ its points are skipped; countZ contributes 4.
        assert!(out.contains("points=4"), "{out}");
        assert!(out.contains('\x1b'), "expected colour escapes");
        assert!(out.contains('●'), "expected a legend");
    }

    #[test]
    fn graph_heatmap_draws_a_shaded_grid() {
        let plain = render_str("graph heatmap id countZ -b 4", INPUT, false);
        assert!(plain.starts_with("countZ vs id\n"), "{plain}");
        // Every point lands in a cell of its own, so the busiest cell holds
        // one: no spread, and each drawn cell takes the lightest shade — what
        // the ramp paints such a grid when colour is on.
        assert!(
            plain.contains('\u{2591}') && plain.contains("points=4"),
            "{plain}"
        );
        assert!(!plain.contains('\u{2588}'), "{plain}");
        let painted = render_str("graph heatmap id countZ -b 4", INPUT, true);
        assert!(painted.contains("\x1b[38;2;"), "{painted}");
        let data = render_str("graph heatmap id countZ -b 2 -D", INPUT, false);
        assert!(data.starts_with("id,countZ,count\n"), "{data}");
        // id 1..4 across two x bands and countZ 5,0,0,9 across two y bands:
        // (1,5) is low x / high y, (2,0) low x / low y, (3,0) high x / low y
        // and (4,9) high x / high y — one point in each of the four cells.
        assert_eq!(data.lines().count(), 1 + 4, "{data}");
        let svg = render_str("graph heatmap id countZ -b 2 -S", INPUT, false);
        assert_eq!(svg.matches("<rect").count(), 1 + 4, "{svg}");
        assert!(parse("graph heatmap a").is_err());
        assert!(parse("graph heatmap a b -c d").is_err());
    }

    #[test]
    fn graph_heatmap_bins_over_the_axis_range_not_the_points() {
        // `-x` *is* the x axis, so the bands cover 0..100 whatever the ids
        // are: the low corner is the range's 0, not id's own minimum of 1.
        let data = render_str("graph heatmap id countZ -b 2 -x 0:100 -D", INPUT, false);
        assert_eq!(data, "id,countZ,count\n0,0,2\n0,4.5,2\n", "{data}");
        // With a point in the far band the second corner shows the range's
        // own step of 50 as well.
        let data = render_str(
            "graph heatmap x y -b 2 -x 0:100 -D",
            "x,y\n1,1\n60,2\n",
            false,
        );
        assert_eq!(data, "x,y,count\n0,1,1\n50,1.5,1\n", "{data}");
    }

    #[test]
    fn graph_heatmap_bins_an_axis_too_wide_to_subtract() {
        // -1e308..1e308 is a span an f64 cannot hold: every point used to land
        // in column 0 and every cell's corner printed as NaN.
        let out = render_str(
            "graph heatmap x y -b 4 -D",
            "x,y\n-1e308,1\n0,2\n1e308,3\n",
            false,
        );
        let rows: Vec<Vec<f64>> = out
            .lines()
            .skip(1)
            .map(|l| l.split(',').map(|c| c.parse::<f64>().unwrap()).collect())
            .collect();
        // One point per cell, three cells, all corners real numbers.
        assert_eq!(rows.len(), 3, "{out}");
        assert!(rows.iter().flatten().all(|v| v.is_finite()), "{out}");
        assert_eq!(
            rows.iter().map(|r| r[0]).collect::<Vec<f64>>(),
            [-1e308, 0.0, 5e307],
            "{out}"
        );
    }

    #[test]
    fn graph_heatmap_grid_is_capped_to_the_canvas() {
        // `-b N` asks for an N x N grid, but a heatmap's grid *is* its canvas:
        // 4096 rows in a six-row chart printed a 4100-line, 16 MB picture. The
        // grid is capped to what the frame can draw, and the chart says so.
        let out = render_str("graph heatmap id countZ -b 4096 -W 40 -H 6", INPUT, false);
        assert!(out.contains("(grid capped to 36x6)"), "{out}");
        assert!(out.lines().count() < 16, "{out}");
        // A grid the canvas can hold is left exactly as asked for.
        let small = render_str("graph heatmap id countZ -b 3 -D", INPUT, false);
        assert!(!small.contains("grid capped"), "{small}");
        let plain = render_str("graph heatmap id countZ -b 3", INPUT, false);
        assert!(!plain.contains("grid capped"), "{plain}");
    }

    #[test]
    fn graph_heatmap_grid_is_capped_only_where_it_is_drawn() {
        // The cap is a property of the picture in this window: `-D` is data,
        // not a chart, so `-b` stands there whole. id runs 1..4 over 20
        // columns (steps of 0.15) and countZ 0..9 over 20 rows (steps of
        // 0.45) — corners the 36x6 canvas grid could not name.
        let data = render_str("graph heatmap id countZ -b 20 -W 40 -H 6 -D", INPUT, false);
        assert_eq!(
            data, "id,countZ,count\n1.9,0,1\n2.95,0,1\n1,4.95,1\n3.85,8.55,1\n",
            "{data}"
        );
        // The same flags drawn in the terminal still cut the grid to the six
        // rows the canvas has, and say so.
        let drawn = render_str("graph heatmap id countZ -b 20 -W 40 -H 6", INPUT, false);
        assert!(drawn.contains("(grid capped to 20x6)"), "{drawn}");
        assert_eq!(
            drawn.lines().filter(|l| l.contains('┤')).count(),
            6,
            "{drawn}"
        );
    }

    #[test]
    fn graph_heatmap_grid_is_capped_to_the_svg_plot_pixels() {
        // An SVG has no cells, but it does have pixels: `-b 4096` asked for
        // 16.7M rects a hundredth of a pixel wide, which is a picture of
        // nothing (and a grid of millions of bins to count into). The grid is
        // cut to the plot area, so a cell is at least a pixel, and the cut is
        // said out loud in the footer like every other thing a chart could not
        // do.
        let big = render_str("graph heatmap id countZ -b 4096 -S", INPUT, false);
        assert!(big.contains("grid capped to 640x364"), "{big}");
        // The background plus one rect per non-empty cell, each a pixel wide.
        assert_eq!(big.matches("<rect").count(), 1 + 4, "{big}");
        assert!(big.contains("width=\"1.00\" height=\"1.00\""), "{big}");
        // A grid the plot area can hold is left exactly as it was asked for.
        let small = render_str("graph heatmap id countZ -b 20 -S", INPUT, false);
        assert!(!small.contains("grid capped"), "{small}");
        assert!(
            small.contains("width=\"32.00\" height=\"18.20\""),
            "{small}"
        );
    }

    #[test]
    fn graph_heatmap_grid_capped_by_the_svg_is_reported_without_b() {
        // The cut is measured against what was *asked for*, not against `-b`:
        // `-W 2000` asks the canvas for 1994 columns, and the SVG's plot area
        // gives 640 of them. That is the same cut `-b 4096` gets, so it is
        // said out loud too — reading the note off `-b` alone left the grid an
        // SVG silently shrank unmentioned.
        let out = render_str("graph heatmap id countZ -W 2000 -S", INPUT, false);
        assert!(out.contains("grid capped to 640x"), "{out}");
    }

    #[test]
    fn color_rule_for_a_dropped_column_is_skipped_not_fatal() {
        // A colour rule on countZ, then countZ dropped by `cols`: the rule is
        // inert (its column isn't in the output), so the run succeeds.
        let out = render_str("color red countZ == '0' | cols id,fieldA", INPUT, true);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "id,fieldA");
        assert_eq!(lines.len(), 5); // header + 4 rows, no error
        assert!(!out.contains('\x1b')); // nothing painted (the column is gone)
    }

    /// The data rows of `out` that hold a colour escape, by 0-based index.
    fn painted_rows(out: &str) -> Vec<usize> {
        let rows = out.lines().skip(1).enumerate();
        rows.filter(|(_, l)| l.contains('\x1b'))
            .map(|(i, _)| i)
            .collect()
    }

    #[test]
    fn color_predicate_reads_the_previous_output_row() {
        // `b` falls by more than 100 into the second row and the fourth.
        let input = "a,b\n1,500\n2,300\n3,290\n4,100\n5,90\n";
        let out = render_str("color red b - prev(b) < -100", input, true);
        assert_eq!(painted_rows(&out), [1, 3], "{out}");
        // The rows are the output's: sorted the other way, `b` rises by more
        // than 100 into the third row and the fifth.
        let out = render_str("color red b - prev(b) > 100 | sort a=nr", input, true);
        assert_eq!(painted_rows(&out), [2, 4], "{out}");
    }

    #[test]
    fn color_comparison_reading_prev_is_false_on_the_first_row() {
        // The first row has no row above it, so there neither comparison holds.
        let input = "a,b\n1,5\n2,7\n3,7\n";
        let out = render_str("color red b == prev(b)", input, true);
        assert_eq!(painted_rows(&out), [2], "{out}");
        let out = render_str("color red b != prev(b)", input, true);
        assert_eq!(painted_rows(&out), [1], "{out}");
        // The rest of the condition is still read there.
        let out = render_str("color red a == 1 || b == prev(b)", input, true);
        assert_eq!(painted_rows(&out), [0, 2], "{out}");
        let out = render_str("color red a == 1 && b == prev(b)", input, true);
        assert_eq!(painted_rows(&out), [] as [usize; 0], "{out}");
        let out = render_str("color red !(b == prev(b))", input, true);
        assert_eq!(painted_rows(&out), [0, 1], "{out}");
        // A comparison that reads only `rownum()` is a plain one.
        let out = render_str("color red rownum() == 1", input, true);
        assert_eq!(painted_rows(&out), [0], "{out}");
    }

    #[test]
    fn color_predicate_counts_the_output_rows() {
        // `rownum()` numbers the rows that reach the output, from 1: the
        // `select` after the rule drops the first input row.
        let input = "a,b\n1,5\n2,-300\n3,7\n";
        let out = render_str("color -c b red rownum() == 2 | select a > 1", input, true);
        assert_eq!(painted_rows(&out), [1], "{out}");
    }

    #[test]
    fn coloured_csv_quotes_a_cell_as_plain_csv_does() {
        let input = "a,b\n\"say \"\"hi\"\"\",\"x,y\"\n";
        let red = |s: &str| format!("\x1b[31m{s}\x1b[0m");
        assert_eq!(
            render_str("color red a != ''", input, true),
            format!("a,b\n{},{}\n", red(r#""say ""hi""""#), red(r#""x,y""#))
        );
    }

    #[test]
    fn color_predicate_paints_matching_rows() {
        // countZ is 5,0,0,9 — paint rows where countZ == 0.
        let out = render_str("color red countZ == '0' | fmt", INPUT, true);
        assert!(out.contains('\x1b')); // some cells coloured
        // Colour off ⇒ no escapes (aligned, but plain).
        let plain = render_str("color red countZ == '0' | fmt", INPUT, false);
        assert!(!plain.contains('\x1b'));
    }

    #[test]
    fn fmt_shortens_numbers_in_numeric_columns_only() {
        // `n` is numeric; `mixed` holds text too, and `id` is text.
        let input = "n,mixed,id\n3.14159265,2.718281828,v1.23456789\n\
                     1234567.5,none,x\n,0.5,y\n";
        assert_eq!(
            render_str("fmt", input, false),
            "        n  mixed        id\n\
             \x203.141593  2.718281828  v1.23456789\n\
             1234567.5  none         x\n\
             \x20          0.5          y\n"
        );
        assert_eq!(
            render_str("fmt -p 0", input, false).lines().nth(1),
            Some("      3  2.718281828  v1.23456789")
        );
        assert_eq!(
            render_str("fmt -f", input, false).lines().nth(1),
            Some("3.14159265  2.718281828  v1.23456789")
        );
        // A suffixed number is still right-justified.
        let human: Vec<String> = render_str("fmt -h", "n\n1234567.5\n2.5\n", false)
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(human, ["    n", "1.23M", "  2.5"]);
        // A colour gradient reads the numbers as they were: 1.5k is painted.
        let painted = render_str("color -g n | fmt -h", "n\n1000\n1500\n2000\n", true);
        assert!(painted.contains("m1.5k\x1b[0m"), "{painted:?}");
    }

    #[test]
    fn fmt_in_colour_bolds_the_header_and_leaves_empty_cells_blank() {
        let out = render_str("fmt", "name,n\nab,\n,22\n", true);
        let lines: Vec<&str> = out.lines().collect();
        let bold = |s: &str| format!("\x1b[1m{s}\x1b[0m");
        assert_eq!(
            lines,
            [
                format!("{}   {}", bold("name"), bold("n")),
                "ab".to_string(),
                "      22".to_string(),
            ]
        );
        // With colour off the table is the same, except for the bold header.
        let plain = render_str("fmt", "name,n\nab,\n,22\n", false);
        assert_eq!(plain, "name   n\nab\n      22\n");
        // An empty header cell gets no escapes either.
        let blank_head = render_str("fmt", ",n\n1,2\n", true);
        assert_eq!(blank_head.lines().next(), Some("   \x1b[1mn\x1b[0m"));
        // A line ends at its last cell with something in it, so an empty last
        // cell leaves no padding behind; a cell's own spaces stay.
        let empty_ends = render_str("fmt", "a,b,c\nxx,,\ny,z  ,\n", false);
        assert_eq!(empty_ends, "a   b    c\nxx\ny   z  \n");
    }

    #[test]
    fn fmt_leaves_empty_cells_blank_under_colour_rules_too() {
        // A row rule paints the cells with something in them; an empty cell
        // gets no escapes.
        let out = render_str("color red n > 1 | fmt", "a,n\n,2\n", true);
        assert_eq!(out.lines().nth(1), Some("   \x1b[31m2\x1b[0m"), "{out:?}");
    }

    const LONG_NOTE: &str = "id,name,note\n1,alpha,a long piece of text here\n2,b,short\n";

    /// A plain screen `width` columns wide that fits tables to it.
    fn fitting(width: usize) -> Screen {
        Screen {
            color: None,
            width: Some(width),
            fit: true,
            links: false,
            stripe: None,
        }
    }

    #[test]
    fn fmt_shades_every_other_data_row_to_the_tables_edge() {
        let screen = Screen {
            color: Some(Depth::Truecolor),
            stripe: Some(Rgb(24, 24, 24)),
            ..fitting(80)
        };
        let shaded = |s: &str| format!("\x1b[48;2;24;24;24m{s}\x1b[0m");
        let input = "name,n\nzz,1\nyy,20\n,3\n";
        let out = render_on("color red name == 'zz' | fmt -s", input, &screen);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "\x1b[1mname\x1b[0m   \x1b[1mn\x1b[0m");
        // A rule's colour is drawn over the stripe, and the gaps are shaded
        // too, so the stripe runs unbroken.
        let red = |s: &str| format!("\x1b[31;48;2;24;24;24m{s}\x1b[0m");
        assert_eq!(
            lines[1],
            [red("zz"), shaded("  "), shaded("  "), shaded(" "), red("1")].concat()
        );
        assert_eq!(lines[2], "yy    20");
        assert_eq!(
            lines[3],
            [shaded("    "), shaded("  "), shaded(" "), shaded("3")].concat()
        );
        // No colour, no stripes.
        let plain = Screen {
            color: None,
            ..screen
        };
        assert!(!render_on("fmt -s", input, &plain).contains('\x1b'));
        // A plain fmt asked for no stripes.
        assert!(!render_on("fmt", input, &screen).contains("48;"));
        // A cell that fills its column leaves no empty shaded gap behind.
        let full = render_on("fmt -s", "a,b\nx,1\n", &screen);
        assert_eq!(
            full.lines().nth(1).unwrap(),
            [shaded("x"), shaded("  "), shaded("1")].concat()
        );
        // A shaded row keeps the padding after its last text cell, and a
        // short row is shaded blank through its missing cells.
        let text = render_on("fmt -s", "a,note\nx,hi\ny,long\nz\n", &screen);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[1],
            [shaded("x"), shaded("  "), shaded("hi"), shaded("  ")].concat()
        );
        assert_eq!(lines[3], [shaded("z"), shaded("      ")].concat());
    }

    #[test]
    fn fmt_links_web_addresses_on_a_screen_that_shows_links() {
        let input = "site,n\nhttps://example.org/a/long/path,1\nnot a url,2\n";
        let link = |url: &str, text: &str| format!("\x1b]8;;{url}\x1b\\{text}\x1b]8;;\x1b\\");
        let screen = Screen {
            links: true,
            ..fitting(80)
        };
        let out = render_on("fmt", input, &screen);
        let url = "https://example.org/a/long/path";
        assert!(out.contains(&link(url, url)), "{out:?}");
        assert_eq!(out.matches("\x1b]8;;").count(), 2, "{out:?}");
        // A cut address still opens the whole one.
        let narrow = Screen {
            links: true,
            ..fitting(16)
        };
        let out = render_on("fmt", input, &narrow);
        assert!(out.contains(&link(url, "https://exam…")), "{out:?}");
        // Without links, no escapes at all.
        assert!(!render_on("fmt", input, &fitting(80)).contains('\x1b'));
    }

    #[test]
    fn web_addresses_are_http_or_https_with_no_spaces() {
        assert!(is_web_address("https://example.org"));
        assert!(is_web_address("http://x"));
        assert!(!is_web_address("https://"));
        assert!(!is_web_address("ftp://example.org"));
        assert!(!is_web_address("https://a b"));
        assert!(!is_web_address("https://a\x1b\\"));
        assert!(!is_web_address("see https://example.org"));
    }

    #[test]
    fn fmt_cuts_text_columns_to_fit_the_terminal() {
        // Every line fits 20 columns: the text columns share one cap, the
        // widest that fits, and a cut cell ends in an ellipsis.
        let out = render_on("fmt", LONG_NOTE, &fitting(20));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines,
            [
                "id  name   note",
                " 1  alpha  a long p…",
                " 2  b      short"
            ]
        );
        // A table that already fits is left alone.
        let whole = render_on("fmt", LONG_NOTE, &fitting(80));
        assert!(whole.contains("a long piece of text here"), "{whole}");
    }

    #[test]
    fn fmt_fitting_keeps_numbers_whole_and_text_readable() {
        let input = "big,note\n123456789012,a long piece of text here\n";
        let out = render_on("fmt", input, &fitting(10));
        // Numbers are never cut, and no text column drops below the minimum,
        // so a very narrow terminal still wraps rather than showing nothing.
        assert!(out.contains("123456789012"), "{out}");
        assert!(out.contains("a long …"), "{out}");
    }

    #[test]
    fn fmt_fits_only_when_asked() {
        let screen = Screen {
            fit: false,
            ..fitting(20)
        };
        let out = render_on("fmt", LONG_NOTE, &screen);
        assert!(out.contains("a long piece of text here"), "{out}");
    }

    #[test]
    fn vis_width_counts_printable_ascii_by_byte() {
        let printable: String = (b' '..=b'~').map(char::from).collect();
        assert_eq!(
            vis_width(&printable),
            UnicodeWidthStr::width(printable.as_str())
        );
        // Anything else is measured by its glyphs.
        for s in ["a\tb", "\x1b[1m", "日本", "e\u{301}", "a\u{200b}b"] {
            assert_eq!(vis_width(s), UnicodeWidthStr::width(s), "{s:?}");
        }
        assert_eq!(vis_width("日本"), 4);
    }

    #[test]
    fn cut_counts_display_columns() {
        assert_eq!(cut("abcdef", 6), "abcdef");
        assert_eq!(cut("abcdefg", 6), "abcde…");
        // A wide glyph that would straddle the limit is left out whole.
        assert_eq!(cut("袋袋袋袋袋", 6), "袋袋…");
        assert_eq!(cut("abc", 1), "…");
        // A long cell is cut the same, however far past the width it runs.
        assert_eq!(cut(&"x".repeat(100_000), 10), format!("{}…", "x".repeat(9)));
        // Glyphs whose width as a string is not the sum of their chars' (an
        // emoji's presentation selector, a tab, a text selector that narrows
        // a glyph) still fit, and are only cut when they have to be.
        let narrowed = "⌚\u{fe0e}".repeat(10);
        for text in [
            "❤\u{fe0f}❤\u{fe0f}❤\u{fe0f}❤\u{fe0f}❤\u{fe0f}",
            "a\tb\tc\td\te\tf",
            narrowed.as_str(),
        ] {
            let short = cut(text, 8);
            assert!(vis_width(&short) <= 8, "{short:?}");
            assert!(short.ends_with('…'), "{short:?}");
            assert_eq!(cut(text, 80), text);
        }
    }

    #[test]
    fn copy_rows_ends_the_rows_in_a_line_break() {
        let header = ["a".to_string(), "b".to_string()];
        let copy = |rows: &[u8]| copy_rows(&mut &rows[..], None, &header);
        assert_eq!(copy(b"1,2").unwrap(), "a,b\n1,2\n");
        assert_eq!(copy(b"1,2\r\n").unwrap(), "a,b\n1,2\r\n");
        assert_eq!(copy(b"").unwrap(), "a,b\n");
        // Where bad bytes are counts from the start of the rows.
        let e = copy(b"1,2\n\xc3(").unwrap_err().to_string();
        assert_eq!(
            e,
            "input is not valid UTF-8: invalid utf-8 sequence of 1 bytes from index 4"
        );
    }

    #[test]
    fn parse_range_reads_a_range_in_pieces_and_counts_every_byte() {
        // A header, then a bit over two pieces of rows, which do not end on
        // a piece's edge.
        let line = "12345,some text!\n";
        let text = format!("h\n{}", line.repeat(2 * PROGRESS_PIECE / line.len() + 100));
        let path =
            std::env::temp_dir().join(format!("csvm-parse-range-{}.csv", std::process::id()));
        std::fs::write(&path, &text).unwrap();
        let progress = Progress::counting();
        let (mut rows, mut counted_midway) = (0usize, Vec::new());
        parse_range(&path, 2, text.len() as u64, &progress, |row, _, _| {
            assert_eq!(row.len(), 2);
            rows += 1;
            counted_midway.push(progress.get());
            Ok(())
        })
        .unwrap();
        assert_eq!(rows, text.lines().count() - 1);
        assert_eq!(progress.get(), text.len() as u64 - 2);
        // Each piece is counted once its rows are done.
        assert_eq!(counted_midway[0], 0);
        counted_midway.dedup();
        assert_eq!(counted_midway.len(), 3, "{counted_midway:?}");
        // The first error stops the reading, within its piece.
        let progress = Progress::counting();
        let mut rows = 0;
        let err = parse_range(&path, 2, text.len() as u64, &progress, |_, _, _| {
            rows += 1;
            Err(Error::Other("stop".into()))
        });
        assert!(err.is_err_and(|e| e.to_string() == "stop"));
        assert_eq!((rows, progress.get()), (1, 0));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn fmt_shows_a_cell_the_parser_unescaped() {
        let input = "a,b\n\"say \"\"hi\"\"\",\"x,y\"\n";
        assert_eq!(
            render_str("fmt", input, false),
            "a         b\nsay \"hi\"  x,y\n"
        );
    }

    #[test]
    fn is_plain_decimal_tells_text_that_reads_as_a_number() {
        for s in ["0", "12", "-3", "+4", "1.5", "-.5", "7.", "007"] {
            assert!(is_plain_decimal(s), "{s}");
            assert!(s.parse::<f64>().is_ok(), "{s}");
        }
        for s in [
            "", "-", ".", "+.", "1.2.3", "1e5", "1,5", " 1", "inf", "--1", "1-",
        ] {
            assert!(!is_plain_decimal(s), "{s}");
        }
    }

    #[test]
    fn fmt_aligns_by_display_width() {
        // A wide (CJK) glyph occupies two terminal columns; alignment must count
        // it as 2, not as one char. With char-count the first column would be 1
        // wide and the 袋 row would gain a stray trailing space.
        let out = render_str("fmt", "v,tag\n袋,x\nab,y\n", false);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines, ["v   tag", "袋  x", "ab  y"]);
    }

    #[test]
    fn color_predicate_is_best_effort_on_non_numeric() {
        // A non-numeric cell in a numeric predicate must not abort the render;
        // the offending row is just left unpainted. (Before the fix this errored
        // with "non-numeric value 'NA'".)
        let input = "amount\n10\nNA\n30\n";
        let out = render_str("color red amount > 20 | fmt", input, true);
        let line = |needle: &str| out.lines().find(|l| l.contains(needle)).unwrap();
        assert!(line("30").contains("\x1b[31m"), "30 should be red: {out:?}");
        assert!(!line("10").contains('\u{1b}'), "10 unpainted: {out:?}");
        assert!(!line("NA").contains('\u{1b}'), "NA unpainted: {out:?}");
    }

    #[test]
    fn color_predicate_with_computed_operands() {
        // Arithmetic works as a predicate operand, and a row where the
        // compound operand errors (NA * …) is left unpainted, not fatal.
        let input = "price,qty\n10,3\n5,NA\n2,4\n";
        let out = render_str("color red price * qty > 20 | fmt", input, true);
        let line = |needle: &str| out.lines().find(|l| l.contains(needle)).unwrap();
        assert!(line("10").contains('\u{1b}'), "10*3=30 painted: {out:?}");
        assert!(
            !line("NA").contains('\u{1b}'),
            "erroring row unpainted: {out:?}"
        );
        assert!(!line("2 ").contains('\u{1b}'), "2*4=8 unpainted: {out:?}");
    }

    #[test]
    fn color_gradient_paints_numeric_column() {
        let out = render_str("color -g countZ green:red | fmt", INPUT, true);
        assert!(out.contains("\u{1b}[38;2;")); // truecolour foreground
    }

    #[test]
    fn color_gradient_bounds_ignore_non_numeric_cells() {
        // A lone non-numeric cell must not collapse the default bounds: the
        // numeric values still span green(min)..red(max). (Before the fix, the
        // bounds fell back to 0..1 and clamped every value to the hi colour.)
        let input = "amount\n10\nNA\n30\n";
        let out = render_str("color -g amount green:red | fmt", input, true);
        let line = |needle: &str| out.lines().find(|l| l.contains(needle)).unwrap();
        assert!(
            line("10").contains("38;2;0;205;0"), // min -> green
            "min should be green, got: {out:?}"
        );
        assert!(
            line("30").contains("38;2;205;0;0"), // max -> red
            "max should be red, got: {out:?}"
        );
    }

    #[test]
    fn color_alignment_unaffected_by_escapes() {
        // The painted and plain aligned output have the same visible layout:
        // stripping ANSI from the coloured render reproduces the plain render.
        let colored = render_str("color red countZ == '0' | fmt", INPUT, true);
        let plain = render_str("color red countZ == '0' | fmt", INPUT, false);
        assert_eq!(strip_ansi(&colored), plain);
    }

    fn strip_ansi(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                // skip until the SGR terminator 'm'
                for d in chars.by_ref() {
                    if d == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    /// A reader that yields the header and five rows, one per read, then
    /// *errors* instead of signaling EOF — standing in for a stream that has
    /// produced some rows but has not ended (an interactive pipe, `tail -f`,
    /// etc.), or for a file too big to read to its end. Returns what `script`
    /// writes over it, or the read error if the run asks for more.
    fn run_paused(script: &str) -> Result<String, Error> {
        let mut out = Vec::new();
        run_paused_into(script, &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }

    /// What `script` has written over the [`run_paused`] reader when the
    /// run asks for more than the reader has yet.
    fn written_by_pause(script: &str) -> String {
        let mut out = Vec::new();
        assert!(run_paused_into(script, &mut out).is_err(), "{script}");
        String::from_utf8(out).unwrap()
    }

    fn run_paused_into(script: &str, out: &mut Vec<u8>) -> Result<(), Error> {
        use std::collections::VecDeque;

        struct PausingReader(VecDeque<Vec<u8>>);
        impl io::Read for PausingReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                match self.0.pop_front() {
                    Some(chunk) => {
                        assert!(chunk.len() <= buf.len());
                        buf[..chunk.len()].copy_from_slice(&chunk);
                        Ok(chunk.len())
                    }
                    None => Err(io::Error::new(io::ErrorKind::WouldBlock, "stream paused")),
                }
            }
        }

        let mut chunks: VecDeque<Vec<u8>> = VecDeque::new();
        chunks.push_back(b"id,val\n".to_vec());
        for i in 0..5 {
            chunks.push_back(format!("{i},x\n").into_bytes());
        }
        let mut reader = io::BufReader::new(PausingReader(chunks));

        let mut plan = parse(script).unwrap();
        prepare_joins(&mut plan).unwrap();
        let header = read_header(&mut reader).unwrap();
        let out_header = plan.resolve(&header).unwrap();
        let opts = RunOpts {
            chunk_size: 1_000_000,
            threads: 1,
            temp_dir: std::env::temp_dir(),
            sort_buffer: crate::sort::DEFAULT_BUDGET_BYTES,
            shard_bytes: DEFAULT_SHARD_BYTES,
        };
        run(&plan, &out_header, &opts, &mut reader, out)
    }

    #[test]
    fn a_head_after_an_inner_or_left_join_stops_the_reading() {
        let right =
            std::env::temp_dir().join(format!("csvm-join-chain-{}.csv", std::process::id()));
        // Two matches for 0, one for 1, none for the others.
        std::fs::write(&right, "id,w\n0,a\n0,b\n1,c\n").unwrap();
        let right = right.display();
        assert_eq!(
            run_paused(&format!("join {right} on id | head 3")).unwrap(),
            "id,val,w\n0,x,a\n0,x,b\n1,x,c\n"
        );
        assert_eq!(
            run_paused(&format!("join -l {right} on id | head 4")).unwrap(),
            "id,val,w\n0,x,a\n0,x,b\n1,x,c\n2,x,\n"
        );
        // Without a head the rows still stream.
        assert_eq!(
            written_by_pause(&format!("join {right} on id")),
            "id,val,w\n0,x,a\n0,x,b\n1,x,c\n"
        );
        // A right join adds the right side's unmatched rows after every left
        // one, so it reads to the end.
        assert!(run_paused(&format!("join -r {right} on id | head 1")).is_err());
        std::fs::remove_file(format!("{right}")).unwrap();
    }

    #[test]
    fn a_joins_right_side_fails_even_with_no_left_rows() {
        let right =
            std::env::temp_dir().join(format!("csvm-join-empty-{}.csv", std::process::id()));
        std::fs::write(&right, "id,w\n1,x\n").unwrap();
        let right = right.display();
        for script in [
            format!("join (add w = num(w)) {right} on id"),
            format!("sort id | join (add w = num(w)) {right} on id"),
        ] {
            let err = run_str(&script, "id\n");
            assert!(
                err.as_ref().is_err_and(|e| e.to_string().contains("'x'")),
                "{script}: {err:?}"
            );
        }
        std::fs::remove_file(format!("{right}")).unwrap();
    }

    #[test]
    fn a_stage_that_needs_rows_in_order_streams_them() {
        // The rows before the pause are out, not held back for the end.
        assert_eq!(written_by_pause("uniq val"), "id,val\n0,x\n");
        assert_eq!(
            written_by_pause("add n = rownum() | select n > 3"),
            "id,val,n\n3,x,4\n4,x,5\n"
        );
        assert_eq!(
            written_by_pause("select id != prev(id) | cols id"),
            "id\n1\n2\n3\n4\n"
        );
        // A blocking stage after them still waits for every row.
        assert_eq!(written_by_pause("uniq val | sort id"), "id,val\n");
    }

    #[test]
    fn head_stops_early_without_reading_to_eof() {
        // `head` must emit its N rows and stop *before* demanding more input.
        // With the bug it tried to fill a whole 1 MB chunk first, so it would
        // block on a real stream; here that shows up as the read error.
        assert_eq!(run_paused("head 2").unwrap(), "id,val\n0,x\n1,x\n");
    }

    #[test]
    fn a_head_bounds_what_a_blocking_stage_after_it_reads() {
        assert_eq!(
            run_paused("head 3 | sort id=nr").unwrap(),
            "id,val\n2,x\n1,x\n0,x\n"
        );
        assert_eq!(
            run_paused("select id != 1 | tail +2 | head 2 | sort id=nr | cols id").unwrap(),
            "id\n3\n2\n"
        );
        // A stateful statement after the window runs over its rows.
        assert_eq!(
            run_paused("head 2 | add n = rownum() | sort id=nr").unwrap(),
            "id,val,n\n1,x,2\n0,x,1\n"
        );
        // However far into the row-by-row stages the head is.
        assert_eq!(
            run_paused("select id != 0 | uniq val | head 1 | sort id").unwrap(),
            "id,val\n1,x\n"
        );
        assert_eq!(
            run_paused("add n = rownum() | select n > 1 | head 2 | sort id=nr").unwrap(),
            "id,val,n\n2,x,3\n1,x,2\n"
        );
        // And with nothing blocking after it, rows stream out.
        assert_eq!(
            run_paused("uniq | head 2 | add n = rownum()").unwrap(),
            "id,val,n\n0,x,1\n1,x,2\n"
        );
        // Without a head, a sort needs every row.
        assert!(run_paused("tail +2 | sort id").is_err());
        assert!(run_paused("sort id | head 2").is_err());
    }
}
