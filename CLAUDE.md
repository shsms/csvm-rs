# csvm-rs — Claude Code guidelines

A Rust port of [csvm](https://github.com/shsms/csvm), a multithreaded CSV
manipulation tool. The original is C++ (PEGTL + a hand-rolled DSL). This port
keeps the execution model but uses a **pipe command language** parsed into a
plain-Rust plan. (It briefly used `tulisp`/Lisp; that was dropped for the pipe
syntax — see git history. The performance backend is unchanged by that swap;
only `parse.rs` is the frontend.)

## The one hard rule: no interpreter in the hot path

`parse.rs` parses the script into a plain-Rust `Plan` exactly once, at startup.
Per-row processing (potentially billions of rows) runs the compiled `Plan` —
column refs are indices, comparisons are monomorphic. The `Plan` contains only
owned Rust data and is `Send + Sync`, shared across worker threads behind an
`Arc`. Nothing parses or interprets the script while rows are flowing.

## Command language (pipe syntax)

A script is a sequence of stages separated by `|`; a newline counts as a
space, so a stage may run over several lines. Commands take comma- or
space-separated arguments. `select` takes a **bare** infix expression (no
surrounding quotes — only string *literals* are quoted).

```text
cols a,b,c | select amount > 1000 && flag == 't' | sort amount=nr id
```

| csvm DSL                         | csvm-rs pipe                                  |
|----------------------------------|-----------------------------------------------|
| `cols(id, a, b)`                 | `cols id,a,b`  (or `cols id a b`)             |
| `!cols(a, b)`                    | `cols -v a,b`                                 |
| `select(a == 't' && b != '0')`   | `select a == 't' && b != '0'`                 |
| `sort(a, b:r)`                   | `sort a b=r`                                  |
| `to_num(a)` / `to_str(a)`        | `add a = num(a)` / `add a = str(a)` (rarely needed) |

- **`cols`** keeps/reorders the named columns; **`cols -v`** keeps everything
  *except* them (like `cut --complement`). Columns can also be referenced by
  **1-based position**: `resolve_col` (`plan.rs`) matches the header name
  first and only then reads a bare integer as a position (so a column
  literally named `2` is never shadowed; out of range is its own error). That
  fallback lives in the one shared resolver, so it works for every column
  reference — `sort 1=n`, `agg count by 2`, `` select `3` > 0 `` — not just `cols`.
  `cols` alone also takes **ranges** (`resolve_col_spec`): `2-4` between two
  positions, or `a:d` between any two references, expanding in header order;
  an exact header name (even one like `1-2`) always wins over the range
  reading. `cols -v` still ignores an unknown name, but a bad position or
  range is an error (`resolve_col_spec` takes an `Unknown` policy that applies
  to a bare name only, so a range endpoint keeps its did-you-mean hint).
  Resolvers that keep a column's name — group keys, agg names, the stats
  `field` column, sort keys, `uniq` lists, and `ColRef`
  (chart titles, expression refs) — rewrite it to the header name, so
  output and `--explain` show `qty`, not `2`. Join keys and `rename`'s
  source name still echo the spec text.
  Backticks are stripped before resolution (`split_list`), so they do not
  force a name reading. In every argument list an unquoted `=` binds
  tighter than whitespace (`rename a = b` is one pair), so the assignment
  sites (`rename`, `add`, `agg`, `sort` flags, `join` keys) all accept spaces
  around it. Column types are tracked by position in
  `Plan::resolve` (see *Implicit conversions*), so a typed column keeps its
  type however a later stage spells it.
- **`select`** operators: `==` (or `=`), `!=`, `< > <= >=`, `=~` / `!~` (regex),
  `^=` / `*=` / `$=` (begins/contains/ends, literal substring — negate with
  `!(…)`), `&&`, `||`, `!`, parens. No word operators, and the only reserved
  words are the number words `inf`/`infinity`/`nan` (any case; a
  `ValExpr::Word` that resolves against a header with a column of that name
  fails, pointing at backticks).
  Operands of the six comparisons are full **value expressions** (the
  `add` grammar below the ternary): bare identifiers are columns (backtick-quote
  a name that isn't a bare identifier, e.g. `` `frequenz-app-edge` ``), numbers
  are numeric literals as in a cell (`1.5`, `.5`, `1e-3`, `inf`, `NaN`),
  `'…'`/`"…"` are string literals, and arithmetic
  (`select price * qty >= 30`), functions (`abs(x) > 1`), and parenthesized
  boolean subexpressions compared as `t`/`f` (`(a >= 0) == (b >= 0)`) all work
  (`Cmp` holds two `ValExpr`s; a column or literal operand takes an inlined
  allocation-free fast path, and any other operand an outlined
  `#[inline(never)]` fallback, which reads `prev()` and `rownum()` as numbers
  without allocating too). `=~`/`!~` and
  the affixes still take a plain column on the left. A `select` reading
  `prev()`/`rownum()` is stateful and runs its rows in order, like a stateful
  `add` (`select val != prev(val)`, `select rownum() % 2 == 1`);
  `color` predicates take them too, but read the *output* rows, wherever the
  `color` is in the script: `compute_styles` gives each row the output row
  above it and its 1-based output index (colour rules render post-run, where
  a rule whose column is missing from the output, by name or by position, is
  silently dropped; any other resolve error in a rule still aborts). A
  comparison with an operand that can take its value from `prev()`
  (`ValExpr::reads_prev`: either branch of a ternary counts, a boolean inside
  the operand does not) is a `BoolExpr::CmpPrev`, picked by the parser: false
  on a row with no row above it, in `select`, `add` and `color` alike, while
  `prev()` as a value reads the row's own cell there. A parenthesized
  expression makes `select (…)` fall out for free, and chaining `select`s ANDs
  them. `select -B N -A M` (grep's context; `-BN` too) is its own
  `Stage::Context`, not a `Stmt`, since a match releases the rows held
  above it: `exec::Context` holds the last `N` unmatched rows and counts down
  `M` after a match, as a `RowStep` in the in-order chain and over
  materialized rows alike. `prev()` in it reads every row entering it. `-A`
  or `-B` is a flag only with a count after it (`-B 1`, `-B1`); otherwise,
  like a second `-v`, it starts the expression as a negated column.
  Comparison mode (numeric / lexical / per-row auto) is covered under
  *Implicit conversions* below.
- **`sort`** specs: a bare `col`, or `col=flags` where flags are `n` (numeric),
  `s` (lexical / string), and/or `r` (reverse) — e.g. `amount=nr`. Multi-key,
  stable. Each key has a `SortMode` (`plan.rs`): a bare column is `Auto`
  (decided per *cell*: a cell that parses as a number orders numerically and
  before every non-number, a blank reading as 0 as in `select`'s auto; text
  follows lexically; NaN/inf are numbers — a total
  order, so it streams and shards without sampling types, and a mixed column
  never aborts), `=n` or a column typed numeric (`add c = num(c)`) is `Numeric`
  (a non-number aborts), `=s` or a column typed text is `Lexical`. The
  external sort's encoded key
  (`encode_key` in `sort.rs`) prefixes an auto key with a one-byte tag
  (number / text), and the in-memory path parses the same cell once through
  `SortStmt::row_key` (`plan::auto_num`) before `SortStmt::compare` orders
  it, so both paths agree byte for byte.
- **`head [N]`** keeps the first N rows reaching it (default 10 when omitted;
  also `head -n N`, `-nN`, `--lines N`, and the obsolete `-N`). Own stage.
  Among the stages at the front of a plan that pass rows on one at a time
  (transforms, stateful ones too, `tail +N`, `uniq`, an inner or left `join`,
  a `select -B`/`-A`), it stops the reading once full, wherever it sits:
  `RowChain` in `exec.rs` runs those stages row by row as the input is read
  (`scan`; for parquet, per batch), and streams the rows out when nothing
  follows, else hands them to the rest of the plan, which runs in memory over
  them (so `uniq id | head 19 | sort qty`
  reads only up to its 19th distinct id). After a single `sort` the stages
  that pass rows on one at a time are a chain over the merge output, so the
  external sort still applies and a full `head` stops the merge; else it
  truncates in the materialized path. A *negative* count
  (`head -n -N`) keeps all but the last N — a separate `Stage::DropLast` on the
  blocking in-memory path. (Byte mode `-c` isn't supported.)
- **`tail [N]`** keeps the last N rows (default 10; same count spellings as
  `head`, via the shared `parse_count`). Blocking — it can't stream/stop
  early, so any plan with `tail N` takes the in-memory path (`Stage::Tail`,
  applied as a drain in `apply_stages_over_rows`). **`tail +N`** (`-n +N`) is
  coreutils' "from row N on": a `Stage::Skip(N-1)` that streams like `head`
  (a `RowChain` step), so `tail +N | head M` stops early, and counts over
  the merge output after a `sort` like `head`; elsewhere it drains in the
  materialized path. Adjacent `head` /
  `tail +N` stages fold into one window when the plan is built
  (`push_window` in `parse.rs`: `skip a | head l | skip b` is `skip a+b |
  head l-b`), so `head 5 | tail +2` streams too.
- **`uniq [cols]`** drops duplicate rows keeping the first, by
  the whole row or the named key columns. Global (not Unix-adjacent), so no
  pre-sort is needed. Among the stages at the front, or after a single
  `sort`, it runs row by row in `RowChain` (see `RowChain::preferred`),
  streaming when nothing blocking follows (O(distinct keys) memory); after
  any other blocking stage it runs in memory. The
  dedup key is the CSV-encoded cells (`uniq_key` in `exec.rs`, a `HashSet`).
- **`stats [cols]`** reduces the input to one summary row per column
  (`field,count,empty,min,max,sum,mean,stddev`); an empty list profiles every
  column. A blocking, *reducing* stage: it streams the input through per-column
  accumulators (`ColStats` in `stats.rs`, O(columns) memory) and rewrites the
  header to the profile schema, so `sort`/`head`/`fmt` compose after it. Type
  detection is lenient (a non-numeric cell ⇒ text column; unlike `num()` it
  never aborts); min/max are numeric for numeric columns, lexical for text;
  sample stddev via Welford. Non-finite values (`NaN`/`inf`) parse as numbers
  but are skipped from the aggregates (still counted as non-empty) so they don't
  poison sum/mean/stddev; `select`/`sort`/`num()` still accept them. `ColStats`
  is deliberately presentation-free so `fmt`'s value-colouring can reuse it.
  Over a **seekable file** `stats` shards, at any `-n`: `over_shards` cuts
  the file into shards of `RunOpts::shard_bytes` (8 MiB,
  `DEFAULT_SHARD_BYTES`), which up to `-n` workers take in turn (worker
  `k` the shards `k`, `k + workers`, …), each building a partial `ColStats`
  from its range read a piece at a time (`parse_range`), and
  `ColStats::merge` (Welford parallel combine) folds them in file order as
  they come; a worker waits with its partial until the fold takes it, so
  about one partial a worker is held at once. The shards follow the
  file's size, not `-n`, so the output is the same at every `-n`, float
  digits included. Counts/`min`/`max` also match one pass over the rows;
  floating `sum`/`mean`/`stddev` may differ from one pass (stdin's
  single-pass streaming path) in their last digits, as the partials add up
  in a different order.
- **`agg [NAME=]FN(col),… [by COLS]`** reduces to one row per distinct key —
  the per-key sibling of `stats` (which reduces globally). `by COLS` gives the
  keys; without it `agg` emits a single global row. The whole argument is
  one item list (`split_specs`, quote-aware for `'`, `"` and backticks; an
  open quote is an error); `by` is the first item that is exactly the bare
  word, and the keys, the column inside a call and the `NAME =` half are
  unquoted alike (`split_name_eq` takes the same three quotes, for `add`
  too). Functions are
  `count/count_distinct/sum/min/max/mean/stddev` (a bare `count` counts rows;
  `count(col)` counts non-empty cells, `count_distinct(col)` the distinct
  ones, told apart by their output text like a `by` key, so a typed number
  counts once per printed rendering — one `HashSet` per group and
  column, merged by union); output cols are named
  `col_func` (`amount_sum`) or `count`, or whatever a `NAME=FN(col)` spec
  gives (`AggSpec.name`). `sum/mean/stddev` are blank for a
  non-numeric column (same policy as `stats`). A blocking, reducing stage
  (`Stage::Group`, `GroupStmt`/`AggSpec`/`AggFunc` in `plan.rs`): the `Grouper`
  in `exec.rs` folds rows into a `HashMap<key, GroupAcc>` keeping first-seen
  order, reusing one `ColStats` (`stats.rs`) per distinct aggregated column —
  O(groups × aggregated-cols) memory. Like `stats` it has streaming and sharded
  fast paths (`group_shape` gates both): stdin **streams** the input through
  one `Grouper` (`run_group_streaming`), and a **seekable file** shards —
  each shard builds a partial `Grouper` and `Grouper::merge` folds them in
  file order (so first-seen group order is preserved; the merge reuses the
  shard's encoded keys). With an aggregate that adds floats
  (`AggFunc::adds_floats`: `sum`/`mean`/`stddev`) the shards are the size-based
  ones of `stats`, at any `-n` but at most `MAX_FLOAT_AGG_SHARDS` (16), so the
  digits do not follow `-n`; without one they cannot change the result, and
  as each shard costs a partial group per key, a file shards one range per
  worker, or streams at `-n 1`. An `agg` combined with a `sort` (or another
  blocking stage) still takes the in-memory path.
- **`join [FLAGS] ITEM[, ITEM…]`** (`ITEM := [(SUBPIPELINE)] FILE [on KEYS]`)
  merges one or more right-side CSVs in by key. Items are separated by
  top-level commas (`split_top_commas` — protects quoted and parenthesized
  commas only, so quote a file path containing a comma; a composite key
  list's commas split too, and the key-continuation step stitches those
  fragments back onto their `on` clause). Either every item has its own
  `on`, or a single trailing `on` is shared by all — mixing errors where
  detectable, but a keyless, paren-less fragment after an `on` clause is
  lexically identical to more keys, so a forgotten per-file `on` surfaces
  at resolve time (`JoinStmt::own_keys` counts the keys from an explicit
  `on` — the item's own, or the shared trailing one; `join_key_err` in
  `plan.rs` hints on the continuation-appended ones). Multiple
  items desugar to one `JoinStmt`/`Stage::Join` per file, left to right — pure
  parser-level sugar, identical to chaining single joins; flags
  apply to every item. A blocking stage: the right `FILE` is run through its optional
  parenthesized sub-`Plan` (a full recursive pipeline — this is the "DAG" node),
  materialized, and built into a `HashMap<key, Vec<right_row_idx>>`; the left rows
  probe it. Type flags `-l/--left`, `-r/--right`, `-F/--full` (inner default);
  unmatched cells pad empty (an unmatched right row coalesces the key value into
  the left key column). `on` keys are `name` or `lname=rname`, composite via a
  list; matching is exact string equality on the CSV-encoded key cells (like
  `uniq`). Output = left cols ++ right non-key cols; a clashing right name is
  suffixed `_r` (configurable per side with `-L`/`-R`, long `--lsuffix`/`--rsuffix` — only
  *clashing* names are touched). `exec::prepare_joins` reads each right file's
  header and resolves its sub-plan *before* the pure `Plan::resolve` (which needs
  the right header to compute the joined schema); `main` calls it between parse
  and resolve. An inner or left join among the stages at the front runs as a
  `RowChain` step (`JoinStep`): the right side's `JoinTable` is built when
  the first left row comes (`RowChain::finish` builds it when none does, so
  a right-side error still shows), and each left row is probed as it is read, so
  its rows stream and a `head` after it stops the reading. A right or full
  join adds the right side's unmatched rows after every left one, so it
  runs in memory (`join_rows`, over the same `JoinTable`), as does any join
  after a blocking stage. The right side must be a file (never stdin). Paren
  groups make `split_stages` paren-aware so the sub-pipeline's `|` doesn't split
  the outer pipeline.
  A file may be a **pattern** (`src/pattern.rs`): `*`/`?` in its file name,
  `{a,b}`/`{x..y}` anywhere, a quoted path never; each brace group and each
  run of adjacent wildcards (`???`) is one part of the suffix. `parse` keeps it
  unexpanded (`JoinStmt.pattern`; the mode server parses on every key, so
  parsing never touches the filesystem); `exec::expand_joins`, called by
  `prepare_joins` and by the mode server's `resolve_joins`, splices one
  `JoinStmt` per matched file with `part` set to what its pattern matched,
  and `JoinStmt::resolve` names each emitted right column `<col>_<part>`
  before clash handling. `split_top_commas` protects braced commas.
  `-L`/`-R` written before an item (after a comma) set that item's
  `lsuffix`/`rsuffix`; the command's own are the defaults.
- **`from [FLAGS] ITEM[, ITEM…] [on KEYS]`** names the script's input:
  the first stage only (`parse_from`; `Plan.from`, never inside a `( … )`
  group), and never with an input file. Items parse as `join`'s
  (`parse_join_items`). `exec::prepare_from`, run in `main` before the
  input is opened (and by the mode server for its header), expands the
  items, returns the first file as the input path, and puts its `(SUB)`
  stages, then a header-only `Stmt::Suffix` for its part (every column but
  the keys), then a `Stage::Join` per other file at the front of the plan;
  `merge_transforms` folds adjacent transforms, so a one-file `from` runs
  exactly as that file given positionally (sharding included). Items after
  one with an `on` must have their own (else a keyless join would cross
  the files), and a part that matched nothing is no part.
- **`fn NAME(PARAM, …) { STAGES }`** defines a pipeline fragment in the script
  prologue (before the first stage); a stage that is exactly `NAME(ARGS)`
  expands it in place. Purely front-end textual macros (`parse_prologue` /
  `FnTable` / `subst_params` / `Builder::expand_fragment` in `parse.rs`):
  arguments substitute by whole identifier outside quoted literals, fragments
  may call fragments (`MAX_FN_DEPTH` caps recursion), and calls work inside
  `join (…)` sub-pipelines because the fn table threads through the sub-parse.
  By `Plan` time no fragments remain, so the hot path is untouched. A fragment
  name used inside an expression gets a whole-stages hint. Design:
  `docs/superpowers/specs/2026-08-26-fn-fragments-design.md`.
- **`color …`** attaches a colour rule (plan metadata, like `fmt`'s output
  mode): `color COLOUR EXPR` paints a row, `-c COL` a cell, `-g COLS RAMP [LO HI]`
  a value gradient (`-g` takes several columns, emitting one `Gradient` rule each
  with the shared ramp/bounds). Predicate rules reuse the `select` expression parser; rules
  resolve against the *output* header and render in `exec::render`, which pads by
  *visible* width so ANSI escapes don't break alignment. Gradients reuse
  `ColStats::num_range` for default bounds. Colours are SGR escapes
  (`src/color.rs`): a named colour in a predicate rule is the terminal's own
  base colour (`31`, `44`, `90`, …, so it follows the theme), while a ramp's
  points and a chart's series colours are exact RGB, written as 24-bit colour
  when `$COLORTERM` is `truecolor`/`24bit` and as the nearest 256-colour
  palette entry otherwise (`color::Depth`, picked by `console::Console`).
  `--color auto|always|never` gates emission (auto = a TTY that is not
  `TERM=dumb`).
- **`rename old=new …`** is a header-only change (resolve renames the header;
  `apply` is a no-op).
- **`add NAME = EXPR`** appends a computed column (`Stmt::Add`), or replaces `NAME`
  in place if it already exists (`AddStmt.pos`, an `AddPos`; `NAME` may also be
  a 1-based position of an existing column, like any other column reference,
  and the header keeps that column's name; inside `EXPR` a bare integer is a
  number literal, so a position there is backticked: ``add 2 = num(`2`)``). On
  a ragged row the replaced cell is padded into place (a missing cell reads as
  blank, so `num()` gives 0), and an appended cell goes at the position in
  `AddPos::Append`, under its header: after blanks on a short row, before the
  extra cells of a long one. `EXPR` is a *value* expression
  (`ValExpr` in `plan.rs`): arithmetic (`+ - * / %`), `++` concat, the function
  set (`round/floor/ceil/abs/int/sqrt/pow/exp/log/log10/log2/sign/min/max/len/
  upper/lower/trim/coalesce/num/str/epoch` — the math functions follow IEEE
  at domain edges, `sqrt(-1)` = NaN, no abort; div/mod-by-zero still aborts;
  `num(x)` casts to a number and aborts on a non-number, `str(x)` casts to
  text, and each types its result so `add c = num(c)` pins column `c`;
  `epoch(x)` reads a date, or a date and time, as seconds since 1970-01-01
  UTC through `datetime::parse_epoch`, the chart axes' parser, and aborts on
  any text that parser refuses, an empty cell included), a
  `?:` ternary
  (reusing `BoolExpr` for the test), constants, and `prev(col)`/`rownum()`. It reuses the `select` tokenizer
  (`lex_expr`, extended with arithmetic operators + context-sensitive sign) and a
  sibling recursive-descent parser (`ExprParser::parse_value`). When
  `add NAME = …` appends `NAME`, `prev(NAME)` reads what the statement wrote on
  the row before (a running sum: `add total = prev(total) + amount`):
  `AddStmt::resolve` passes the new name down, `ValExpr::resolve` puts its
  `prev()` at the position the column takes (a plain reference to it is still
  unknown), and after the statement runs, `Stateful::apply` saves the cells its
  `prev()` reads. The appended cell is empty while the expression runs, so
  `prev(NAME)` is empty on the first row. When `NAME` already exists,
  `prev(NAME)` in its own `add` is a resolve error that points at a new
  column instead. `eval` takes an
  `EvalCtx { prev_row, rownum }` and returns an owned `Field`. A pure `add` is
  per-row and **shardable** (rides every path); an `add` reading `prev`/`rownum`
  is `is_stateful()` and runs its rows in order, so its output is
  `-n`-independent: row by row in `RowChain` (`Stateful`) when it is among
  the stages at the front, or after a single `sort`, streaming when nothing
  blocking follows (the rows of the chunks before a failing row are written
  first, as in any stream), else on the **in-memory ordered path**; it never
  shards (`run_file`, `stats_shape` and `group_shape` check
  `Stmt::is_stateful`).
  The new column carries the expression's **static type** (numeric / text /
  untyped,
  `ValExpr::static_type` — including a type inherited from a typed column or
  a `?:` whose branches agree; `num(x)` is numeric and `str(x)` text, so
  `add c = num(c)` is how a column is pinned), so later comparisons against it
  are typed the same as against the expression itself.
- **`fmt`** sets the output mode to whitespace-aligned (`column -t`); it's a
  `Plan.output` flag, applied by `exec::render` (`align_and_write`) after the
  run produces CSV (so the executor itself is unchanged). With no stage, a CSV
  input is copied as it is into the text `exec::render` reads
  (`exec::copy_rows`, called from `main.rs`), with a line break added after a
  last row that has none. Columns whose data cells are all numeric are
  right-justified (digits line up); text columns are left-justified.
  With colour on, the header row is bold; only a stripe colours an empty cell.
  `exec::render` takes an `exec::Screen` (colour depth, terminal width, and
  `fit`); with `fit` — a terminal and no pager, which would scroll sideways
  instead — `fit_widths` cuts every text column wider than one shared cap
  (the widest that fits, floor `MIN_FIT`) and `cut` ends a cut cell in `…`.
  Numeric columns are never cut. With `Screen.links` (`Console::links`:
  colour on and stdout the terminal; through a pager, only one that
  `Pager::shows_links` — `less` 581+), a cell that
  `is_web_address` (`http(s)://`, no spaces or control characters) is wrapped
  in an OSC 8 hyperlink to its whole text, even when the shown text is cut.
  `fmt -s` (`--stripes`, `TableOpts.stripes`) shades the
  first data row and every other one after it with `Screen.stripe`, from
  the first cell to the table's edge (through a short row's missing cells
  too), under the rules' colours. `main` gets the shade from
  `Console::stripe` (colour on and stdout the terminal, not `TERM=dumb`)
  before a pager starts: it asks `term::background` (OSC 11 to the
  terminal stdout is on, then DA1, whose reply ends the wait early; at most
  a second, and not with keys typed ahead, from a background job or of a
  terminal that is not the process's own; else `$COLORFGBG`), and
  `color::stripe` moves it 18 steps a channel lighter on a dark background,
  darker on a light one.
  In a numeric column (`numeric_columns`, read before any cell changes),
  `shorten_numbers` rewrites the data cells through `field::table_num`: a
  cell with more than `TableOpts.decimals` digits after its point (six by
  default, `-p N` or `-p=N`; `-f` is `None`, every digit) is rounded, its
  trailing zeros dropped, and a negative one that rounds to zero shows `0`.
  A plain decimal of at most 15 significant digits, zeros at the end not
  counted, rounds on its own digits, a half away from zero
  (`field::Decimal`: `2.675` to two decimals is `2.68`). Any other cell
  rounds through the float, where an exact half
  goes to the even digit; when the shortest text that reads back as the
  number has no more decimals than that, it is used as it is, so rounding
  never turns `0.1` into `0.10000000000000001`. A cell with no more
  decimals keeps its own spelling (`2.50`), and so does a cell with an
  exponent that rounding leaves at the same value (`1e5`, but `1e-7` shows
  `0`).
  `-h` (`human`) shows a number whose absolute value is 1000 or more once
  rounded to three significant digits (a half rounding as above)
  with a k/M/G/T/P/E suffix (powers of 1000), and one too big for E with an
  exponent (`1.23e300`).
  Colour rules are computed on the cells as they were. `-f` and `-p` are
  exclusive, and each flag is taken once.
- **`graph KIND COLS [flags]`** is a chart **sink**: it draws from the columns
  reaching it instead of emitting CSV, so it must be the *last* command (the
  parser rejects anything after it). Without a `KIND` the first word is a
  column and the columns choose (`default_graph_kind`): `graph X Y…` is a
  line chart, `graph COL` a histogram, a bare `graph` an error listing the
  kinds; `GraphSpec.kind_named` says which, so resolve can suggest a kind
  for a first column that looks like a mistyped one. Plan metadata
  (`Plan.graph`, `GraphSpec` in `plan.rs`), not a stage — like
  `fmt`/`color` it renders in `exec::render` from the buffered output,
  reusing the whole executor upstream. The **data
  model is `src/chart.rs`**: `chart::frame` builds the `Frame` (title, labels,
  size, `Glyphs`, ramp, colour/log flags, and the `Dest` — `Terminal`, `Svg` or
  `Data` — worked out once from the flags, so what follows the terminal, what
  caps a heatmap's grid and which consumer runs all read the one field) and
  `chart::collect` reads the
  charted columns out of that buffer, in that frame, into one `ChartData` per
  kind (`HistData` / `BarData` / `SparkData` / `XyData` / `HeatData`). Cells it
  cannot use are dropped *loudly* — non-numeric or empty (`skipped N
  non-numeric`), outside an axis range (`clipped N out of range`), not positive
  under `-l` (`dropped N non-positive`), a non-numeric `-c` cell (`N
  non-numeric colour cells`) — each counted in a `chart::Drops`, which
  `exec::render_graph` — frame, collect, notes, then the consumer — turns into
  `Frame.notes` in one fixed order (truncated, skipped, clipped, dropped,
  colour, grid capped), printed under the chart: the
  "strict and loud" policy, worded and ordered in one place. **Three
  consumers**, one per `Dest`, read that one model: `graph::render` (the terminal chart,
  `src/graph.rs`), `svg::render` (`-S`, `src/svg.rs`, hand-written XML, no dep) and
  `chart::to_csv` (`-D`, the chart's own data as CSV). The model keeps *real*
  values throughout: a log axis is applied at draw time (`chart::value_pos` /
  `bar_value` / `hist_len`), so the labels, the summaries and `--data` all read
  the numbers that came out of the pipeline. Charts:
  - `graph hist COL` — `HistData::build` bins values (Sturges' default, capped
    at 50; `-b` overrides, `-x` sets the binned span) into horizontal block bars
    with an eighth-block fractional tail.
  - `graph bar LABEL V[,V2…]` — one diverging bar per row anchored at a zero
    baseline (negatives extend left). Several value columns make a row a
    *group*: one line per series, the label on the first line, a legend below,
    and the series palette in place of `-r` (which a group rejects). The
    *drawn* labels are capped at `MAX_BARS=50` (a group counts once), overflow
    reported; `-D` writes them all. Under `-l` the baseline is a value
    of 1 and a value that is not positive gets no bar at all (its number still
    prints). Use after group-by.
  - `graph spark COL` — a one-line sparkline (eighth-height blocks), a long
    series bucket-averaged down to the chart width.
  - `graph scatter X Y[,Y2…]` / `graph line X Y[,Y2…]` — points (line:
    Bresenham segments) on a 2×4 `Braille` canvas in a labelled frame. Multiple
    y-series get distinct colours (`render_xy`, when `--color`) with a legend;
    one braille canvas per series, first-series-wins per shared cell.
    `chart::collect_xy` picks the X mode (a `graph::XAxis`): **numeric**
    (plotted as-is); else **temporal** — if every X cell parses as a timestamp
    (`crate::datetime::parse_epoch`, no dep), plot at true epoch positions;
    else the **row-index fallback** (categories) — plot against the 1-based
    ordinal, which the renderers read off the axis (`graph::spacing_note`) to
    flag as `even row spacing`, in the terminal title and the SVG footer note
    (so an `-x` range there ranges over row ordinals). A partially-numeric X keeps the strict drop-bad-rows behaviour.
    The bottom axis is *graduated* with intermediate ticks
    (`x_label_row`/`place_ticks`): numeric uses round 1/2/5×10ⁿ values
    (`nice_ticks`), time interpolates and drops the date to `HH:MM:SS` when
    every tick is the same day, categories show only the end cells; tick count
    adapts to width (so `-s` adds more), labels that collide are dropped. A
    single y-series is painted per braille cell when terminal colour is on: by
    `-c/--color-by`'s value where the script named such a column, else — with
    `-r` — by point *density*, how many points landed in the cell (a cell lit
    only by a connecting segment has no count and stays plain). Density is a
    per-cell count, so it is terminal-only; `-c` colours the SVG's points too,
    though an SVG `line` is one polyline and shows no per-point colour.
  - `graph heatmap X Y` — a 2-D histogram: `chart::heat_counts` counts the
    points in each cell of a grid (the canvas by default, an N×N grid with
    `-b N`, itself capped to whatever draws it — the canvas *in the terminal*,
    where the grid *is* the canvas, and `svg::PLOT_W`×`PLOT_H` pixels in an
    SVG, so a cell is at least a pixel; either cut is reported as `grid capped
    to CxR`, in the terminal tail or the SVG footer, while `-D` draws nothing
    and keeps the whole `-b`, up to `MAX_CELLS`) and shades them by that
    count — the full block painted along the ramp when terminal colour is on
    (`-r`, else the default `Ramp`), else one of five
    block shades. `-l` is the *count* axis here, not y: both of a heatmap's
    own axes are binned. The X column goes through the same three modes a
    scatter's does.

  Flags (`flag_value` in `parse.rs` takes every spelling):
  size — `-W/--width N`, `-H/--height N`, `-s/--scale F`, `-A/--ascii` (the
  ASCII `Glyphs` set, for terminals without block/braille glyphs);
  axes — `-x/--xrange lo:hi`,
  `-y/--yrange lo:hi`, `-l/--log`, `--xlabel T`, `--ylabel T`; other —
  `-b/--bins N` (the hist bins, or an N×N heatmap grid; the other kinds accept
  it and ignore it — it, `-W` and `-H` are capped at 4096 cells, since each one
  sizes an allocation), `-t/--title T`, `-r/--ramp lo:hi`, `-c/--color-by COL`,
  `-D/--data`, `-S/--svg`. `chart::chart_size` sizes the chart: `-W`/`-H` win,
  else the terminal's width (`src/term.rs`: `$COLUMNS`, else a `TIOCGWINSZ`
  ioctl through `libc` — read only when stdout is a terminal and there is no
  `-o`, and passed on by `chart::frame` only for a chart drawn *in* the
  terminal, so `-D` and `-S` do not change with the window) or `BASE_W`=80,
  and `BASE_H`=15 rows, both × `-s`, and the result
  clamped to the same `MAX_CELLS` ceiling the flags carry, so `-s` cannot ask
  for the allocation `-W` may not. A range *is* the
  axis: the chart spans exactly it and the values outside are dropped and
  counted — except a bar, which clamps to the axis edge and still prints its
  real value. `-l` log10-scales the *value* axis: y for scatter/line/spark,
  the bar length for bar, the count for hist/heatmap (there it draws
  `log10(count + 1)`, so an empty bin stays at zero and a count of 1 is still
  visible). `-y` ranges that same axis, except on a heatmap, where it ranges
  the y bins, not the count (hist takes no `-y` at all; its `-x` sets the span
  the bins cover). `check_graph_arity`/`check_graph_flags` (`parse.rs`) reject
  a wrong column count, a flag a kind has no use for (`-c` off scatter/line,
  `-r`/`-c` on several y-series, `-r` on a grouped bar, `-x` on bar/spark,
  `-y` on hist) and a
  non-positive `-y` bound under `-l` (heatmap excepted, its `-l` is the count
  axis); `-D` and `-S` are exclusive, since both own the normal output.
  `--explain` reads the whole spec back (`exec::describe_graph_opts`): the
  kind, its columns, and every option that is not a default, in one fixed
  order. `-D`'s
  shapes: `bin_lo,bin_hi,count` per hist bin, every label and its values for
  bar (`--data` is never capped), `bucket,VALUE` per spark cell (so the row count is at most the
  chart width, which for `-D` is `-W` else 80 — a shorter series passes through as it is),
  the raw x cell plus the numeric ys for scatter/line, and `X,Y,count` lower
  corners of the non-empty cells for heatmap. `-r/--ramp` means "colour by
  value", and which value depends on the kind: the bin count for hist, the bar
  value for a single series (a grouped bar takes no `-r`), the level for a
  spark cell, point density for a single-series scatter/line, the cell count
  for a heatmap. The SVG takes the ramp for hist, a single-series bar and
  heatmap (and for `-c`'s points); a spark's polyline and the terminal-only
  density do not reach it. `-c/--color-by COL` colours by a third column's
  value, falls back to the default `Ramp` when there is no `-r`, and wins over
  the density when both are given. PNG (needs a raster dep) is the remaining
  export follow-up (`todo.org`).
- There are no conversion commands: `to-num`/`to-str` (and the underscore
  spellings) are rejected with a hint pointing at `add c = num(c)` / `str()`.
- `parse` first strips `#`-to-EOL comments (quote-aware: `'…'`/`"…"`/`` `…` ``
  protect a literal `#`), then `split_stages` splits on a lone unquoted `|`
  only: a newline counts as a space, in `-f` files too, so a stage may run
  over several lines. A `||` (or) and a `|` inside a string literal or any
  `( … )`, such as a `join (…)` group, are left intact, and empty stages
  (`a | | b`, a `|` at the end) are dropped. A script that leaves out a `|`
  usually fails where the next command is read as more of the stage before
  it;
  `parse::note_missing_pipe` (called by `main` and the mode server on any
  placed error, parse or resolve) puts ``missing `|` before `WORD`?`` first,
  before the message (`Error::with_note`, which also puts the message on one
  line), when the error's place covers a word that starts a line but not a
  stage (nor follows a line ending in `,`, or in an operator in a `select`,
  an `add` or a `color` condition: `parse::continues_stage`) and names a
  command (not `fn`; a removed one too, so its advice is reached) or a
  defined fragment. A parse error inside a fragment's body has no place in
  the script, so `expand_fragment` adds the same note from the body's text;
  a column error from a body stage is placed on the call, with no note.
  `parse.rs` is a hand-written tokenizer plus a recursive-descent expression
  parser producing the `BoolExpr`/`Cmp` IR (and the `ValExpr` value IR for
  `add`). The grammar is **single-pass**: each position parses once as a
  boolean-or-value (`BV` in `ExprParser`) and lookahead settles which — no
  backtracking, so parse time is linear in the script and errors point at the
  offending token. They point at it in the script too: a compile error that
  can be placed is an `Error::At`, its span a byte range of the whole script
  (`strip_comments` blanks each comment with spaces, so the offsets after it
  hold). `lex_expr` records each token's range; `Builder::place_in` puts
  an expression error on the part the parser names (`ExprParser::fail_on`:
  a whole call, an operator's operand), else on the token at its cursor; an
  unknown command goes on its word, and the stage loop puts anything unplaced
  on its stage. Text that is not a slice of the script
  (a fragment's expansion) falls back to the calling stage. `Error::At`
  displays as the bare message; `main` adds `error::excerpt`, the script
  line with `^` markers (bold red when stderr takes colour). Errors found
  at resolve time are placed too: the parser records where each part of the
  plan was written (`plan::Sources` of `plan::Written`, per stage and
  statement, a fragment's parts at its call), with every column the part
  reads and where it is written (`Builder::read_column`: expression
  identifiers, list items, sort/rename/agg names, join left keys, graph
  columns and `-c`). `Written::place` puts an unknown column on the first
  place the part names it, any other error on the whole part; a join's
  right key, looked up in the right file, goes on the whole join.
  An error an expression meets while rows run is placed too, with
  `plan::Span` (two `u32`s, a byte range of the script) on the nodes that
  can fail or give a value that is not a number — `ValExpr::Arith` (each
  operand; a zero divisor goes on the right one), `Neg` (its operand),
  `Func`, `Concat`, `Bool`, `Cond` (the whole part) and each `ColRef`
  (where an expression names it) — and `main` prints a placed run error
  with the same excerpt. Other run errors, such as a `sort KEY=n` cell
  that is not a number, have no place. `ExprParser::span_of` records the
  spans; an expression that is not a slice of the script (a fragment's
  expansion, or a join's sub-pipeline inside one) takes its stage's span
  (`Builder::stage_at`, the call). The spans cost the hot path nothing:
  they sit in room the nodes already had (`ColRef::name` is a `Box<str>`
  for that), `Cmp` stays its size (it has no spans; for a numeric
  comparison `Cmp::place` finds the failing side again off the hot path,
  and any other error comes from inside a side, placed already), and each
  placing call is `#[cold]`/`#[inline(never)]`. A `color` rule drops its
  errors, so it sets `EvalCtx::errors_dropped` and `Cmp::place` leaves
  them as they are.
  Check a change here with callgrind instruction counts: a bigger `Cmp`
  turns `Stmt`'s tag into a niche, and a helper returning
  `Result<f64, Error>` costs each operand a copy.

## Implicit conversions (there are no conversion commands)

csvm requires explicit `to_num` before numeric comparison/sort and `to_str`
before output. csvm-rs makes these implicit, and has no conversion commands:
the casts `num(x)` / `str(x)` in an `add` are the only explicit type signal
(`add c = num(c)` converts `c` in place and pins it numeric).

Each comparison resolves to one of three modes at compile time (`CmpMode` in
`plan.rs`, decided by `CmpMode::decide` from the operands' **static types** —
`ValExpr::static_type`, which takes a lookup for `Col`/`prev` leaves and
types a `?:` only when both branches agree; visible per-compare as
`:num`/`:str`/`:auto` under `--explain`). The parser knows no column
types and leaves every compare `Auto`; the mode is decided once, in
`Plan::resolve`, from the operands' static types plus a **position-keyed**
type map it threads through the statements (`add` sets a column's type from
its expression, `cols` reorders the map, `agg` keeps its keys' types and
types its aggregates, `stats` types its profile columns, a join keeps the
left side's), so a type follows the column however it is spelled — `add qty
str(qty) | sort 2`, a rename in between, a `cols` reorder, an `agg` on the
column. A non-numeric literal in a numeric compare is therefore reported at
resolve time: still before any row is read, but after the input is opened.
The three checks below run **in order**, so a numeric signal wins
over a string one (`add c = str(c) | select c > 5` is still `Numeric` — the
numeric literal decides). `sort` mirrors this per key with its own `SortMode`
(a bare `sort c` auto-detects per cell; `=n`/`=s` or a typed column pin it at
resolve time — see the `sort` bullet above):

- A comparison with a **statically numeric side** (a numeric literal,
  arithmetic, a numeric function such as `num()`, `rownum()`, or a column
  typed numeric by `add`) ⇒ `Numeric`: both sides parse to `f64` (a
  non-number aborts the run).
- A comparison with a **statically string side** (a string literal, `++`
  concat, a boolean value, a string function such as `str()`, or a column
  typed text by `add`),
  **or an `==`/`!=` between two untyped sides** ⇒ `String`: lexical. (Equality
  stays lexical because numeric equality on floats is fragile.)
- An **ordering (`< > <= >=`) between two untyped sides** ⇒ `Auto`: decided
  *per row* — if both cells parse as numbers, order numerically, else fall back
  to lexical. This kills the old footgun where `select qty > stock` silently
  compared `"100" < "9"` as text. It's reproducible (a function of the two
  values, not a sampled type) and never aborts; the successful `f64` parses are
  reused so the common all-numeric case costs the same as an explicit cast.
  Pin a genuinely-text column back to lexical with `add c = str(c)`.
- Numbers always serialize correctly on output — no `str()` needed to print.
  A number prints in plain notation to 15 significant digits and at least
  six decimals, but no decimal past the 17th significant digit, trailing
  zeros trimmed (`field::format_num`): `1e-7` prints `0.0000001`, `0.1 +
  0.2` prints `0.3`, the float's noise past the 15th digit left out, and
  `1727136000.123456` keeps its six decimals. From 1e9 up those extra
  decimals can show the noise (`1e11 + 0.1` prints `100000000000.10001`),
  and from 1e17 up a number prints its whole value. A chart's labels are
  shorter (`graph::label_num`: at most six decimals).
- `add c = num(c)` / `add c = str(c)` are the explicit **type overrides**,
  affecting later column-vs-column comparisons and the default sort mode for
  that column.

Numeric coercion: trim, empty ⇒ `0.0`, else parse `f64`; non-numeric is an error
that aborts the run with the offending value (matches csvm's `to_num`
strictness) — except in `Auto` mode, where a non-number quietly drops to lexical
for that row instead of aborting.

## CSV spec (the "input spec")

Hand-rolled zero-copy, quote-aware scanner over each chunk (uses `memchr`).
`csv::parse_line` finds the commas of a line with no quote in one scan: eight
bytes at a time (`bytes_eq`) for short fields, `memchr2_iter` when the line is
longer than 16 bytes for each field the line before had (`parse_chunk` counts
them before handing the row on). From a line's first quote on it reads field
by field (`parse_fields`).
- `,`-separated, `"`-quoted fields; `""` is an escaped quote inside quotes;
  quoted fields may contain commas.
- **No embedded newlines in fields** — a row is a line. This is required for the
  parallel chunked reader (input is split into ~1 MB chunks at line boundaries)
  and matches csvm's model.
- UTF-8 in, UTF-8 out. First line is the header.
- Unchanged borrowed fields are written back verbatim (zero re-encoding); only
  fields that needed unescaping or were converted to numbers allocate. A row
  every statement left as read (`Stmt::keeps_cells`: `select`, `rename`),
  and that went through only stages that move rows but not cells (`head`,
  `tail +N`, `uniq`, `sort`), is written as its line (`csv::write_unchanged`)
  when the line holds no quote and no carriage return, the only bytes writing
  its cells could change.

`csv` / `csv-core` were evaluated; the hand-rolled scanner was chosen because the
parallel-chunk + zero-copy-borrow design needs to slice fields directly out of
the chunk buffer. A `csv`-backed strict mode could be a future option.

## Parquet input (optional `parquet` feature)

The first cut of the pluggable-format roadmap. **Off by default** to keep the
lean dep tree — `--features parquet` pulls `parquet` + `arrow` + codecs (the same
"gate dep-needing formats" rule the SVG-vs-PNG split follows). `src/parquet.rs`
(cfg-gated) wraps the arrow `ParquetRecordBatchReader`:
- Selected by a `.parquet` extension or `--format parquet`; `--format csv`
  forces CSV. Parquet's metadata is in the file footer, so it needs a **seekable
  file** — stdin is rejected, and `--header` errors (the schema *is* the
  header). Without the feature, a parquet input errors with a build hint.
- The schema gives the header **and types**: numeric columns decode straight to
  `Field::Num`, so the implicit-typing engine works with **no cast**; bool ⇒
  `t`/`f`; null ⇒ empty cell. Only flat primitives (int/uint/float/string/bool)
  are supported — any other column type (temporal/decimal/binary/nested, and a
  dictionary/categorical-encoded column whose arrow type is `Dictionary`) errors
  by name in `validate_schema`. Numbers join the `f64` model, so an int64/uint64
  magnitude above 2^53 loses integer precision on read (the same limit CSV hits).
- `exec::run_parquet` drives it: each arrow `RecordBatch` is transposed columnar
  ⇒ rows of owned `Field`. A lone non-stateful transform, or no stage at
  all (`exec::row_statements`), **streams** batch by batch (O(batch)
  memory) and, with `-n>1`, **shards across row groups**
  (`run_parquet_sharded`/`process_row_groups`): the row-group indices are split
  into contiguous per-worker blocks (`partition_row_groups`), each worker decodes
  its block via `ParquetReader::open_row_groups`, and the serialized outputs
  concatenate in file order — the parquet mirror of CSV's `run_sharded` (~3.2× on
  4 cores; a single-row-group file can't shard). Anything else materializes:
  the stages at the front that pass rows on one at a time run through
  `RowChain` as the batches decode (`decode_through`), so a full `head`
  among them stops the decoding; their rows stream out when nothing
  follows, else the rest runs on the staged in-memory path.
- Follow-ups (`todo.org`): column/row-group projection push-down (only decode the
  columns the plan touches), more column types (temporal/decimal/dictionary), and
  parquet *output* (the `Sink` half). `gen_parquet` (feature-gated example) writes
  a multi-row-group fixture for trying / benchmarking it.

## Execution model

- Main thread streams the input file in chunks into a bounded MPMC channel.
- A `Plan` is a list of **stages** split at `sort` boundaries (mirrors csvm's
  `tblock`s: statements before a sort form one stage, the sort is its own stage,
  statements after form another).
- No-sort plans over a **seekable file** with `-n>1` are **sharded**: each
  worker reads its own line-aligned byte range (no central reader),
  applies the stage with borrowed rows, and outputs are concatenated in file
  order. stdin (or `-n1`) streams chunk-by-chunk instead. Fully zero-copy.
- **Streaming reads what's available, not a full chunk.** The streaming paths
  (`head`, `tail +N`, `uniq`, a stateful statement and a `select -B`/`-A`
  through `RowChain`'s `scan`; a lone transform or no stage at all through
  `scan` at `-n1`, or through `stream_transform_parallel` with `-n>1`) read
  via `next_chunk_available` (a single `read` completed to a line boundary,
  into a `ChunkSpace` kept from chunk to chunk) and
  flush output per chunk, so a slow or unbounded stream emits promptly
  instead of stalling until a 1 MB buffer fills (which made `head` hang and
  `select` withhold output). `sort` and the
  in-memory fallback still fill large chunks via `next_chunk` (they must read
  all input before emitting, so batching wins there).
- `sort` is a blocking stage handled by a **parallel external merge sort**
  (`src/sort.rs`, modeled on csvm): the driver reads raw input blocks; up to
  `-n` workers each parse + apply the pre-sort statements, **serialize each row
  to bytes once**, compute an **order-preserving encoded key**, and sort their
  block into a run (kept in memory, or spilled to a temp file past the budget as
  length-prefixed key + line records, so the merge never re-derives a key from
  the rounded serialized line). `--sort-buffer` is split in half: one for what
  the workers hold at once, `BLOCKS_PER_WORKER` blocks each of at least
  `MIN_BLOCK` (256 KiB), which caps the workers and sizes the blocks; the other
  for the runs kept in memory, counted by their allocations, so peak memory
  stays near the budget.  A single-threaded binary-heap k-way merge then picks
  the smallest key and emits the row's already-serialized bytes via a callback —
  no per-field allocation, no re-serialization on output. A block is a
  contiguous input range, so its sequence number keeps the merge stable. The
  stages after the sort that pass rows on one at a time (statements, stateful
  ones too, windows, `uniq`, an inner or left `join`, a `select -B`/`-A`) run
  on the merge output as a `RowChain` in `run_staged`, and a full `head` stops
  the merge; anything else
  after the sort materializes. The row's serialized form is the `LineFormat`:
  the output CSV line when only windows follow the sort
  (`RowChain::only_windows`), else the typed cell codec (`encode_row` /
  `decode_row`), which keeps a `Field::Num` exact for the statements after the
  sort instead of handing them its rounded output text.
- When all of the input can be read, a run that fails on a bad row names the
  first bad row at every `-n`: shards are read back in file order, and the
  parallel stream's writer and `Sorter::finish` take the workers' results in
  chunk or block order too. Input that is not UTF-8 fails the whole chunk or
  shard piece it is read in, so a bad row in it is not reached, and where those
  pieces start can depend on `-n`. A stream still reports a bad row in an
  earlier chunk first. The external sort, whose workers run the statements
  before it and make its keys, and the in-memory path read all of their input
  before they report a row's error, so there the read error comes first.

`Field<'a>` (`Str(&'a str) | Owned(String) | Num(f64)`) serves both paths: the
streaming path uses `Field<'chunk>` borrows; crossing a stage boundary calls
`into_owned()` to get `Field<'static>`. Compiled statements are generic over the
lifetime, so there is one `apply` implementation.

## Embedding

`csvm::embed::run(script, input)` runs a script over a CSV file, or a Parquet
file in a build with the `parquet` feature, in-process, as `main` would. It
returns an `embed::Output`:

- the output columns, typed. A column is `Values::Num` (NaN for an empty
  cell) when every non-empty cell is a number, as `numeric_columns` decides,
  and no cell reads as an id (digits only, after a `+` or with a leading zero:
  `+5`, `02134`); or when it has rows and every cell is empty. Otherwise it
  is `Values::Text`. Numbers come through csvm's output text, so they keep
  its 15 significant digits.
- the cells the `color` rules paint (`embed::Paint`, from `compute_styles`,
  so a `prev()` reads the output rows as in the terminal), within the header's
  columns.
- notices.

A script of blanks and comments passes the input through; one of `fn`
definitions only is an error, as in the CLI. The caller draws its own table
and charts, so `fmt` is dropped silently and a `graph` sink with a notice. A
`from` stage is refused at its place, since the caller names the input.
Errors keep their spans and get `main`'s missing-`|` note.

`embed::run_with` also takes an `embed::JoinOpts`: the folder a relative join
path starts from, and a check on each file a `join` reads, by its canonical
path. `run` starts from the working directory and allows any file. Either way
only regular files with UTF-8 paths are joined. A wildcard (`*`, `?`) matches
only the allowed files. A refused file named in full or in braces fails like a
missing one, with "may not be read here" at the join. An allowed file is read
by the canonical path that was checked; a link inside the folder changed
between that check and the read is not caught.

For an editor, `embed::marks` gives a script's coloured spans and its first
error (unknown columns only when the caller passes the input's header), and
`embed::suggest` gives the completion items at a byte offset, through the
mode server's own dispatch (`complete::items_at`), with the header carried
through the stages before the cursor, no file names, and no `from` stage,
which a run refuses.

Both take an `embed::JoinHeaders`, which the caller keeps between calls.
It holds the mode server's `Headers` cache: a joined file's first line is
read again when its size or time changes, and at most its first MiB is
read. The cache keeps at most 64 files: when it holds 64 and reads a
file, new or changed, it forgets all the others.

A first line over 1 MiB, counting its line break, is an error in `marks`,
and `suggest` offers no columns after its join, though a run reads it in
full.

A big `sort` spills to a new folder in the temp directory, which only this
user can read and which is removed after the run. A name already taken is
skipped. The output is re-read with `csv::parse_records`, which, unlike the input
scanner, lets a quoted cell hold a line break. It runs at `-n 1` and adds
nothing to the hot path.

## CLI

`csvm [-o/--output OUT] [-n/--threads N] [-f/--file FILE] [-t/--temp-dir DIR]
[--chunk-size SIZE] [--sort-buffer SIZE] [--color WHEN] [--no-pager]
[--no-progress] [--explain] [-V/--version] [SCRIPT] [INPUT]`. The script is the
first positional; the input
file is an optional **second positional** (awk-style; default stdin, a bare `-`
is stdin). With `-f FILE` the pipeline is read from a file (awk-style) and the
single positional is the input. At most one input is accepted (a second
positional is an error); a script whose first stage is `from` names its
own input (`exec::prepare_from`), and `main` swaps its first file in as
the input (`--header`/`--format` then apply to it, and are refused when
`from` joins several files). Long options take `--flag VALUE` or `--flag=VALUE`.
`--chunk-size`/`--sort-buffer` accept K/M/G (binary)
suffixes. `--header a,b,c` treats the input as headerless with those column
names, so the whole input is data (file shards start at byte 0); `--header -`
auto-names the columns `c1,c2,…` (main peeks the first line to count them — for
stdin it reads the line and chains it back). It applies to the main input only:
a `join` right file always carries its own header. `--color` honors
`NO_COLOR`/`CLICOLOR_FORCE` under `auto`. How output is shown is decided in
the library, not in `main`: `main` reads a `console::Console` (the flags, the
variables, and what stdout goes to, a `console::Sink`) and asks it. On a
terminal (not `TERM=dumb`), a `fmt` table, a `graph` chart, help and
`--explain` are paged (`src/pager.rs`, when `Console::pages`):
`$CSVM_PAGER`, else `$PAGER`, else `less`, run through `sh -c` like git, with
`LESS=FRX` when unset; `less` also gets `-S` for a table and, from release
608, `--header=1` for a table at least as tall as the window
(`Console::fills`) — never a shorter one, as `--header` turns `-F` off.
Dropping the `Pager` waits for it; `--no-pager` or a pager of `cat` / empty
turns it off. A run past a second draws a progress line on stderr
(`src/progress.rs`): a `progress::Progress` is a shared count of the input
read (bytes, or rows of a parquet input: `progress::Unit`) that
`run_file` takes with its `exec::InputFile` (the path and data range), and
that its file reader (`progress::Counted`) and the shard workers
(`parse_range`, per ~4 MiB piece once parsed) add to. `main` passes
its counter in and counts a stdin stream itself; a join's right file runs
with one that counts nothing. A `progress::Meter` thread redraws the line
and clears it on drop.
`Console::meter` turns it on when stderr is a terminal (not `TERM=dumb`) that
nothing else draws on: stdout a file, or the terminal with buffered
`fmt`/`color`/`graph` output — not a pipe (it may feed `less`) — and the input
not typed at the terminal; `--no-progress` turns it off. A parquet input is
counted in rows (`progress::Unit`): `ParquetReader` adds each batch it hands
out, against the footer's `parquet::num_rows`. The meter is dropped before
the pager starts.
Help lives in one registry
(`src/help.rs`): `--help`/`csvm help` print the overview, `csvm help CMD` (name
or alias) a command's forms + example, `csvm help TOPIC` the `operators`/
`colors`/`types`/`sizes` pages; a test cross-checks the registry against
`parse::COMMANDS` so the help can't drift (the overview's command list is
generated from it). Usage errors show only the brief synopsis. Defaults:
stdin/stdout, threads = the core count (`available_parallelism`, capped at
1024 like any `-n`; `-n 1` is the explicit serial run; a file's `stats` and
`agg` come out the same at every `-n`),
chunk = 1 MB, sort buffer = 256 MiB. (csvm used `-f IN` for *input*; this port
reuses `-f` for the *script* file and takes input positionally — flags
otherwise mirror csvm.)

`--inkline-mode` (alone) makes csvm a mode server for inkline
(`src/mode_server.rs`; inkline's `docs/mode-protocol.md` describes the
inkline mode protocol): `mode_server::serve` reads requests on stdin and
answers each on stdout. The `inkline-mode-protocol` crate, a git
dependency on `github.com/shsms/inkline-mode-protocol`, reads requests
and writes replies. Its `serve` loop calls the `Mode` trait, which
`mode_server::Session` implements. A request's first `:arg` is the
command's name as typed (`csvm`, `c`, `./target/debug/csvm`); csvm skips
it (`Request::words`).
For a colour request, `Session::colors` runs `cli::parse_at` (a usage
error says which argument it is about) and `parse::parse_recorded`, the
real parser with a
`parse::Recorder` that notes each part's byte range and kind where the
parser reads it (`Builder::note`; a `|` between stages is a `separator`, a
`||` an `operator`); a plain `parse` passes no recorder and
builds the same plan. The first error is sent on its place: a usage error on
its argument, a parse error on its span, or, when a readable regular input
file is named (on the line, or as a `from` stage's first file:
`named_input_header`), a `Plan::resolve` error against its header. A
`raw` argument (one bash will still change) may become other words or
none, so no usage
error is sent when one is at or before the error's argument (anywhere on the
line, for an error about the whole line: `Usage::whole_line`), no parse
error when one is at or before the script (one after it is taken to stay
one argument that is not an option), and no column error when any argument
is `raw`. The input's header and each join file's are kept per file
(`Headers`), a failed read too, until the file's size or modification time
changes. Relative paths are taken from the request's `:cwd`; the mode
server never changes its own directory. `main` runs `serve` before it reads
a `Console`, so the mode server never pages, never writes colour and never
asks the terminal anything. `serve` flushes after the greeting and after
each `:end`, and returns when stdin ends. A request that breaks the
protocol ends it with exit status 1 and the reason on stderr; a closed
stdout, or a connection reset (inkline's socket closed with a reply still
unread), ends it quietly: the crate's `serve` returns `Ok` for both.
The first line, `inkline-mode 1 indent complete`, names `indent` and
`complete` (`Session` sets `Mode::INDENT` and `Mode::COMPLETE`), so
inkline also sends `:indent` and `:complete` requests: the same
`:cwd`/`:arg` blocks, then `:at ARG OFFSET` before `:done`.
`mode_server::indent` finds the script as for colours and answers
`:depth NEW CURRENT` from `parse::depths`, `CURRENT` being `-` when the
line the split is on stays as it is, or only `:end` when `:at` is not in
the script or the script is `raw`; a malformed `:at` breaks the protocol
like any bad request. `parse::depths` is one pass over the text, not the
parser, since the line being typed is usually inside a bracket not yet
closed: over `strip_comments`' output, with the parser's quotes, a
`Nesting` gives each line a level. Any `(`, `[` or `{` left open at the
end of a line puts the lines after it one step deeper than the line that
opened it, or, when that is a group's own first line (`join (select f(`),
one step deeper than the group's lines, one step however many open on
that line; a line that starts with the closing bracket goes back one step
from the bracket's lines, and so does the rest of a line after a closer of
a bracket opened on an earlier line (`b) {` after `fn f(a,`); a line after
one ending with an operator or `,` is one step deeper than where its stage
started (its first line's level, or its group's when that is deeper), but
only in a stage's own text (the top level, a `join ( … )` group or an `fn`
body, found from the stage's first word): inside any other bracket it
stays at that bracket's level; a lone `|` starts a stage at its bracket's
level; blank and comment-only lines change nothing; a line that starts
inside a quote is at the quote's line's level.
`NEW` is the level of the text after the split; `CURRENT` is sent only
when the cursor's line starts with a closing bracket that closes an open
one, so a line indented by hand never moves. Each open bracket is kept on
one stack per closing kind, so a closer finds what it closes without a
walk, and the pass stays linear. Nothing on the run path calls it.

`:complete` requests are answered by `Session::complete`: it finds the
script as `indent` does (`script_args`),
then hands the script and the cursor's offset to `complete::find`
(`src/complete.rs`). `find` reads the text before the cursor once, with
the parser's own rules for quotes, comments, stages, `join ( … )` groups
and `fn … { }` bodies, so a half-typed script still gets a place, then
looks ahead for the end of the word and a group's file. It returns a
`complete::Found`: `place` (a `complete::Place` — the start of a stage, a
command's flag, a column, an expression, a `join`/`from` item's file, or
nothing), `word` (the run of word bytes around the cursor, any leading
`-`/`--` or a name's backticks included, or a file's whole path — every
item replaces it), and `group` (a `complete::Group` —
the script itself, a `join ( … )` group with the file named after it
when the line has one, or an `fn` body). At the start of a stage the
items are `help::COMMANDS`'s names, noted with `CmdHelp.summary`, and the
script's own `fn` names, noted `fn` (`complete::command_items`). In a
command's flag place they are that command's flags — `CmdHelp.flags`, a
list of `Flag { names, help }` — one item per spelling, noted with the
flag's `help` (`complete::flag_items`). In an expression they add the
built-in functions, `Func::NAMES` plus `prev` and `rownum`, each item its
bare name, noted `function` (`complete::function_items`). In a file's
place, `Session::file_items` lists the directory typed before the last
`/` (from `:cwd`, through the cached `Headers::list`), the entries that
start with the rest in natural order, hidden ones only after a typed `.`,
none for an unquoted pattern; `complete::file_item` notes each `file` or
`directory` (ending in `/`) and double-quotes a path that is not plainly
one (letters, digits, `_./-+~`, no leading `-`, which would read as a
flag), leaving a directory's quote open, and a file's too when a closing
quote already follows the word. A word after an opening `"` in a file's
place (after nothing or a group) is a file too, running to before the
next `"` on the line, before any `|`, when a blank, `)`, `,`, `|` or `#`
follows it or it ends the script, else to the end of the path; its items
are all quoted, so a quoted directory can be gone on into. Where a command
or an expression takes a column, `Session::columns_at` finds them: the
input's header (`named_input_header`, else `input_header`) carried
through the stages before the cursor's one, by the same `Plan::resolve`
header rules `check_columns` runs over the whole script — except inside a
`join ( … )` group, where
the header is that group's own file's, read from `:cwd` by `join_header`
(so another argument's rawness does not touch it), carried through the
group's own stages, and inside an `fn` body, where there is no header to
check a column against, so `columns_at` returns none there.
`complete::column_item` turns each column name into an item, noted
`column`: the name itself when it is a plain identifier that does not
read as a number (`inf`/`NaN` included), else in backticks, so
`first name`, `a-b`, `2024` and `inf` are all offered quoted; a name
backticks cannot hold either (empty, or holding a backtick or a line
break), or whose item text is over `MAX_TEXT_BYTES` (4 KiB), is left out. The
crate's `write_items` also leaves out an item whose text holds a control
character other than a tab, which `column_item` and `file_item` still give
(`embed::suggest` offers such a column item unchanged). A
`raw` argument anywhere on the line makes `input_header` return `None`,
so the pipeline's columns are left out; the commands, flags, functions
and a join group's columns still come. A `raw` script gets no items,
since `script_args` returns none for it. The crate's `write_items`
writes the reply, within its `MAX_ITEMS` and `MAX_ITEM_BYTES` limits;
when not all items fit (`items_fit`), csvm's `mode_server::typed_first` has
put the items that start with the typed part of the word first. The crate's
`serve` then applies its own `typed_first`, whose rule differs a little from
csvm's.

## Performance

Benchmarked against the C++ csvm (`gen_csv` 3M rows / 151 MB, warm cache).
csvm-rs is faster on every case tried — filter, projection, and sort, at both
`-n 1` and `-n 8` (sort by ~3x). The wins came from: a zero-copy scanner +
compiled plan; sharded file reads (no central reader/channel for transforms);
reusing a projection scratch buffer (no per-row alloc); and a sort that
serializes once in the parallel workers, sorts an encoded key, and lets the
serial merge just copy line bytes.

### Known pass-2 opportunities

- Sort run generation is parallel and the intermediate merges are
  **multi-level + parallel** (groups of `fanout=32` runs are consolidated
  across the workers, so huge inputs stay FD-bounded). The **final** merge is
  still single-threaded; parallelizing it (and, for parquet, projection/filter
  push-down into the reader) is what's left.
- The order-preserving string sort key uses a `\0` terminator; a string sort
  key containing a literal NUL byte (never produced by normal CSV) would order
  slightly off. Numeric keys are exact.

## Roadmap

The pipe language is deliberately built to grow: new verbs are a parse arm plus
a `Stmt`/`Stage`. `join` is implemented (`Stage::Join`, a sub-`Plan` right side —
the `Plan` is now a small DAG). The computed `add` column is implemented
(`Stmt::Add`, the `ValExpr` value engine; `prev`/`rownum` take the ordered
in-memory path). Group-by aggregation is implemented (`Stage::Group`,
`group … | agg …`), as is terminal-native graphing (`graph
hist/bar/spark/scatter/line/heatmap`, the `src/chart.rs` model drawn by
`src/graph.rs`, `src/svg.rs` and `chart::to_csv`). Pluggable input formats have
begun: **parquet read** ships behind
the optional `parquet` feature (`src/parquet.rs`, see above). Planned (see
`todo.org` for design notes): parquet projection push-down and *write*,
JSON-lines output, and PNG chart export. TSV / a delimiter flag,
concatenating several inputs, and naming a file's columns by hand (`as
NAME`) or by its whole file stem were considered and rejected for good.
`from` and file patterns (2026-10-06) are the narrow form that was taken
up instead: they join on keys rather than concatenate, and name columns
only by what a pattern varied, as a suffix, so a numeric part stays a bare
identifier (`value_1`, where a prefix would need backticks).

## Conventions

- Git identity: `Sahas Subramanian <sahas.subramanian@proton.me>` (author +
  committer), passed per-command. Default branch `main`.
- Commits: imperative subject, no prefix tag, no AI co-author footer.
- Run `cargo fmt` and `cargo clippy` before committing; keep both clean. CI
  (`.github/workflows/ci.yml`) enforces fmt, `clippy --all-targets -D warnings`,
  `cargo test`, a release build, and `cargo bench --no-run` on every push and PR.
- `src/lib.rs` holds the library; `src/main.rs` is a thin CLI shim so internals
  are unit-testable.
- What csvm does only on a terminal (the pager, the progress line, the
  background question behind `fmt -s`) is tested end to end on a pty the
  test plays: `tests/support/pty.rs` runs a `sh -c` line with the pty as its
  controlling terminal, records what it draws, and lets the test type keys,
  answer the terminal's questions and read its mode afterwards.
