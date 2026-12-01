# csvm-rs

A fast, multithreaded CSV manipulation tool. Pipelines are written in a small
shell-pipe-style language:

```sh
csvm "select amount > 1000 && flag == 't' | cols -v flag" input.csv
```

The script is **parsed once** into a plain-Rust execution plan; the per-row hot
path runs that plan with **no interpreter involved**.

## Build

```sh
cargo build --release        # binary at target/release/csvm
cargo test                   # unit + integration tests
make install                 # build --release, then install to your user bin dir
```

No external services or path dependencies; just `cargo build`. `make install`
builds the release binary and copies it to your XDG user-binaries directory
(`systemd-path user-binaries`, typically `~/.local/bin`).

## Usage

```
csvm [-o OUT] [-n THREADS] [-f FILE] [-t TEMPDIR] [--chunk-size SIZE]
     [--sort-buffer SIZE] [--color WHEN] [--no-pager] [--no-progress]
     [--explain] [SCRIPT] [INPUT]
csvm --inkline-mode
```

The input file is an optional **second positional**, like `awk 'prog' file`:
`csvm 'select x > 1' data.csv`. Omit it (or pass `-`) to read stdin, or
name the input in the script itself with a first `from` stage.

| Argument / flag    | Meaning                                                     |
|--------------------|-------------------------------------------------------------|
| `SCRIPT`           | the pipeline (first positional; required unless `-f`)       |
| `INPUT`            | input file (optional next positional; default stdin, `-` ⇒ stdin) |
| `-o, --output OUT` | output file (default: stdout)                               |
| `-n, --threads N`  | worker threads (default: the core count; `<=0` ⇒ 1, `>1024` ⇒ 1024) |
| `-f, --file FILE`  | read the pipeline from `FILE` (awk-style; then `SCRIPT` is omitted) |
| `-t, --temp-dir`   | directory for sort spill files (default: system temp)       |
| `--chunk-size SIZE`| input chunk size; `K`/`M`/`G` suffix ok (default: 1 000 000) |
| `--sort-buffer SIZE`| in-memory budget before `sort` spills; `K`/`M`/`G` ok (default 256 MiB) |
| `--header NAMES`   | input has no header row; `a,b,c` names the columns, `-` names them `c1, c2, …` |
| `--color WHEN`     | `auto` (TTY only, not `TERM=dumb`), `always`, `never`; honors `NO_COLOR`/`CLICOLOR_FORCE`. Gradients are 24-bit when `COLORTERM` is `truecolor`/`24bit`, else 256-colour |
| `--no-pager`       | never page (see below)                                      |
| `--no-progress`    | never show the progress line on stderr (see below)          |
| `--explain`   | print the compiled plan and exit                            |
| `--inkline-mode`   | be a mode server for [inkline](https://github.com/shsms/inkline): answer its colouring, indenting and completion requests on stdin (see below); takes no other arguments |
| `-h, --help`       | usage overview (`csvm help CMD` for one command's detail)   |
| `-V, --version`    | print version and exit                                      |

Long options also accept the `--flag=value` form (e.g. `--color=always`).

On a terminal, a `fmt` table, a `graph` chart, help and `--explain` go through
a pager, like git's: `$CSVM_PAGER`, else `$PAGER`, else `less` (with
`LESS=FRX` when `LESS` is unset, so output that fits on one screen is just
printed). A table gets `less -S`, so long lines scroll sideways instead of
wrapping, and one taller than the window also `--header=1` (less 608 and
later), so its header row stays on screen. `--no-pager`, or
`CSVM_PAGER`/`PAGER` set to `cat` or empty, turns it off; so does
`TERM=dumb`. A `fmt` table shown on the terminal with no pager is fitted to
the window instead: text columns are cut with `…`, numbers never are. With
colour on, a cell holding an `http://` or `https://` address is a clickable
link (an OSC 8 hyperlink) in terminals that support them: only on the
terminal, never into a file or a pipe, and through a pager only when it is
`less` 581 or later, which passes them on.

In a `fmt` table, a column of numbers shows at most six decimals:
`3.14159265` shows as `3.141593` and `2.50000000` as `2.5`, while a cell with
six or fewer, like `2.50`, shows as written. So does a cell with an exponent,
like `1e5`, unless rounding changes it: `1e-7` shows as `0`. A half rounds away
from zero in a number with no exponent and up to 15 significant digits, zeros
at the end not counted: with `-p 2`, `2.675` shows as `2.68`. Any other number
rounds as its float does, so `2.675e0` shows as `2.67`. `-p N` (`--precision`)
shows at most `N` decimals and `-f` (`--full`) every digit.
`-h` (`--human`) shows a number whose absolute value is 1000 or more once
rounded with three significant digits and a k, M, G, T, P or E suffix, for
powers of 1000: `1234567` shows as `1.23M`, and a number too big for E as
`1.23e300`.
Only the table changes; CSV output and `color` rules still see every digit.

`fmt -s` (`--stripes`) shades the first data row of a table and every other one
after it, with colour on the terminal: a little lighter than the terminal's
background on a dark one and a little darker on a light one. csvm asks the
terminal for its background (OSC 11) and, when it does not answer, reads
`$COLORFGBG`; knowing neither, it draws no stripes.

A run that takes more than a second shows how much input it has read on
stderr — a percentage of a file, a byte count for stdin — and clears the line
when it ends. It shows only when stderr is a terminal nothing else draws on
meanwhile: output to a file, or a `fmt` table or chart still being built.
Output into a pipe (which may be feeding `less`) or input typed at the terminal
gets none, and `--no-progress` turns it off. For Parquet input it counts rows,
out of the total the file's footer gives.

A script error shows the line it is on with the place marked:

```
csvm: expected a column, number, string, or function, found '>'
  cols a | select a >> 1
                     ^
```

So does an error an expression meets while the rows run: the divisor that
is zero, or the operand that is not a number.

```
csvm: division by zero in expression
  select qty < 10 | add per = amount / qty
                                       ^^^
```

The first input line is the header; columns are referenced by name. For a
seekable file, the work is sharded across `-n` threads (the core count by
default; `-n 1` runs serially). A streaming input
(stdin) emits output as rows arrive rather than buffering a full chunk first.

## Colouring scripts as you type

[inkline](https://github.com/shsms/inkline) can colour a csvm script inside
its quotes while you type it, and underline a mistake with csvm's own
message under the line. csvm does the work as a mode server for inkline:
`csvm --inkline-mode` reads inkline's requests on stdin and answers each
with the colours of the script, found by csvm's own parser (a `|` between
two stages is sent as a separator, which inkline draws in the operator
colour unless you set a `separator` colour), and the first thing csvm
would stop at: a bad option, a script that does not parse, or a column the
input file does not have. Add these lines to inkline's `init.el`:

```elisp
(inkline-define-mode 'csvm-mode '("csvm" "--inkline-mode"))
(setq inkline-command-mode-alist '(("csvm" . csvm-mode)))
```

In inkline, a command mode gives one command's arguments their own
colours, indentation and error checks. The first line defines one,
`csvm-mode`, served by `csvm --inkline-mode`; the second makes the `csvm`
command use it. The entry `"csvm"` also covers a path to csvm, such as
`./target/debug/csvm`.
An alias needs its own entry: for `alias c=csvm`, use
`'(("csvm" . csvm-mode) ("c" . csvm-mode))`. Both commands then share one
csvm process.

Column errors need an input file named on the line (or a `from` stage
naming one), and no argument that
bash will still change, such as `$f`, `*.csv` or `-o $out`: it may become
other words, or none. When such an argument comes before the script, as in
`csvm -o $out 'cols a' data.csv`, no error in the script is shown either,
since csvm may then take another argument as its script. A script that
bash will still change, such as `"select a > $min"`, is not coloured or
checked. csvm reads a file's header again only when the file changes;
inkline shows the new answer once you change the command's arguments, or on
the next line. A script given with `-f` is not coloured, but the options on
the line are still checked. inkline's `docs/mode-protocol.md` describes the
requests and replies (the inkline mode protocol).

inkline also asks csvm where a new line of a script goes, counted in steps
of `inkline-indent`. A stage at the top of the script is one step in from
the line the command is on, and then:

- any `(`, `[` or `{` left open at the end of a line puts the lines after
  it one more step in (one step past the group's lines, for one opened on
  the first line of a `join ( … )` group or an `fn … { … }` body, as in
  `join (select f(`), and a line that starts with the bracket that closes
  it goes back one step. So does the rest of a line after a bracket in it
  that closes one opened on an earlier line: in `fn f(a,` then `b) {`, the
  body is one step in and its `}` lines up with `fn`;
- a line after one that ends with an operator (`&&`, `||`, `+`, `-`, `*`,
  `/`, `%`, `?`, `:`, `=`, `==`, `!=`, `<`, `>`, `<=`, `>=`) or a `,` is one
  step further in than its stage, however many lines continue: than the
  line the stage started on, or than the `join ( … )` group or `fn` body
  it is in when that is further in. Inside any other `(`, `[` or `{`, the
  line stays at the bracket's level;
- a line that starts a stage, with its `|`, is at the level of the bracket
  it is in.

When you press Enter, only a line that starts with a closing bracket moves;
any other line stays where you put it. With inkline's `inkline-indent` at 4:

```
csvm "select amount > 0
    | add amount1 = amount * (
        (price > 0 ? price : 1)
        - 1
    ) * (
        qty < 185 ? 0 : 1
    )
    | add yn = qty < 185 ?
        '' : 'yes'
    | color -g amount1 green:red
    | head -n 25" /tmp/huge.csv

csvm "add x = f(
        g(
            1
        )
    )"

csvm '
    fn prep(n) {
        rename value=n
        | cols -v metric
    }

    prep(pv)
    | head
' pv.csv
```

A line that starts with its operator, such as `? a : b` on a line of its
own, goes at its stage's level, not one step further in: indent it by
hand, and it is left where it is. csvm reads the brackets with its
parser's own rules, so a bracket inside a quote or a comment does not
count, and a script with a mistake in it is still indented. A script that
bash will still change is not.

csvm also offers completion items for inkline's own menu: the commands,
with their one-line help, a command's flags after a `-`, the columns
wherever a command takes them, inside an expression the columns and
csvm's functions, and the file names (from the shell's directory, or the
one typed before a `/`) where a `join` or `from` item takes its file.
Each row is marked `m`, with a short note. With the cursor at the end of
the script:

```
$ csvm 'select am' data.csv
m  amount      column
m  amended_at  column

$ csvm 'sort id | co' data.csv
m  cols   keep or drop columns
m  color  colourise output
```

The columns are the ones at that point in the script: the input file's
header (or a `from` stage's first file's), carried through the stages
before the cursor's one, or, inside a `join ( … )` or `from ( … )` group,
that group's own file carried through its stages (an
`fn` body has no header to check columns against, so none are offered
there). A name a script cannot write bare, such as `first name` or `2024`,
is offered in backticks, as the script needs it; a name backticks cannot
hold either is left out. So is a column or file name that holds a control
character other than a tab: a reply cannot carry one. A backticked name does
not work in `color -c`, `color -g` or `graph -c=COL` (`--color-by=COL`), and a
name with a blank in it cannot be one of `graph`'s positional columns
(`graph -c COL` takes one). The input file's columns need the same readable
input file the colouring above does: an argument bash will still change
anywhere on the line, such as `$f` or `-o $out`, leaves them out (the
commands, flags and functions still come, and so do the columns inside
a `join ( … )` group, which reads its own file).
A reply holds at most 1000 items; when
a very wide file has more columns than that, the ones that start with
what is typed come first. A script given with `-f`, or one that is
itself `raw`, gets no completion items at all: with `-f` the script is
not on the line to place the cursor in, and a `raw` script is not the
text csvm would get.

## The command language

A script is a sequence of stages separated by `|`. A newline counts as a
space, so a stage may run over several lines. Each stage is a command with
comma- or space-separated arguments:

| Command            | Does                                                       |
|--------------------|------------------------------------------------------------|
| `cols a,b,c`       | keep these columns, in this order                          |
| `cols -v a,b`      | keep everything *except* these columns                     |
| `cols 1,3 2-4 a:d` | columns by 1-based position, position range, or name range |
| `select EXPR`      | keep rows where `EXPR` is true                             |
| `select -B N -A M EXPR` | also keep `N` rows before and `M` after each match (like grep) |
| `sort SPEC...`     | sort rows (stable, multi-key; `col=nr` flags: `n` numeric, `s` string, `r` reverse) |
| `head [N]`         | keep the first `N` rows (default 10; `head -n -N` keeps all *but* the last N) |
| `tail [N]`         | keep the last `N` rows (default 10; blocking); `tail +N` starts at row `N` (streams) |
| `uniq [cols]`      | drop duplicate rows, keeping the first (whole row or by key; global) |
| `stats [cols]`     | summary stats per column (count/empty/min/max/sum/mean/stddev) |
| `agg [NAME=]FN(col)… [by cols]` | aggregate per group (count/count_distinct/sum/min/max/mean/stddev); `NAME=` names the output |
| `from [(SUB)] FILE[, …] [on KEYS]` | read the named files as the input (first stage), joined on keys when several |
| `join [(SUB)] FILE on KEYS, …` | merge right-side files in by key (inner/left/right/full) |
| `fn name(a,b) { … }` | define a reusable pipeline fragment; call as `name(x,y)` |
| `color …`          | colour output by condition or value gradient (rendered with `fmt`) |
| `rename old=new …` | rename columns (header only; row data unchanged)           |
| `add NAME = EXPR`  | append a computed column (replaces `NAME` in place if it exists) |
| `fmt [-s] [-f\|-p N] [-h]` | whitespace-aligned table (`column -t`); numbers right-justified, at most six decimals; in colour, a bold header; `-s` stripes the rows; `-p N` shows at most N decimals, `-f` every digit; `-h` shows `1.23M` for 1234567 |
| `graph hist COL`   | terminal histogram of a numeric column (sink; must be last) |
| `graph bar LABEL V[,V2…]` | one horizontal bar per row and value column (sink; use after group-by) |
| `graph spark COL`  | one-line sparkline of a column (sink)                       |
| `graph scatter X Y` / `line X Y` | braille scatter/line plot, multi-series (sink) |
| `graph heatmap X Y` | 2-D histogram on a grid, each cell shaded by its point count (sink) |
| `graph X Y[,Y2…]` / `graph COL` | with no chart type: a line chart, or one column's histogram (sink) |

`graph` flags: size — `-W/--width N`, `-H/--height N`, `-s/--scale F`,
`-A/--ascii`; axes — `-x/--xrange lo:hi`, `-y/--yrange lo:hi`, `-l/--log`,
`--xlabel T`, `--ylabel T`; other — `-b/--bins N` (the hist bins, or an N×N
heatmap grid), `-t/--title T`, `-r/--ramp lo:hi`, `-c/--color-by COL`,
`-D/--data`, `-S/--svg`. A range is the axis: a value outside it is dropped
and counted, and only a bar draws to the edge instead (still printing its real
value). `-D` writes the chart's own data as CSV instead of drawing it. Run
`csvm help graph` for the rest.

Arguments may be separated by commas or spaces (`cols a,b,c` ≡ `cols a b c`),
and an `=` may have spaces around it (`rename a = b`, `agg total = sum(x)`).
A `#` outside quotes starts a comment to end of line. A column name with a comma or space can be
backtick-quoted in any command — `` cols `first, last`,age ``. A bare integer
that is not a column name is a 1-based position, in any command that names a
column (`sort 2=nr`, `agg count by 1`); with `--header -` that is the natural way in.

### Per-command detail

The table above is the overview. For any command's exact forms, flags, and an
example, run **`csvm help CMD`** (e.g. `csvm help join`, `csvm help add`).
Concept pages: `csvm help operators` (the `select`/value operators), `colors`,
`types`, `expr` (the `add` grammar), and `sizes`. This help is generated from the
same registry the parser uses, so it never drifts from the implementation.

A few things worth knowing up front:

- **`select` takes a bare expression** — `select amount > 1000 && flag == 't'`.
  Single-quote the whole script so the shell keeps `>`/`|`/spaces. Operators:
  `== != < > <= >=`, `=~`/`!~` (regex), `^=`/`*=`/`$=` (begins/contains/ends),
  and `&& || !` with parens; a leading `-v` negates the whole expression.
  `-B N` / `-A M` (or `-BN` / `-AM`) also keep the `N` rows before and `M`
  after each match, as grep does:
  `add d = value - prev(value) | select -B1 d > 10000` shows each jump with
  the row before it. Mark the match itself with `color`.
- **Conversions are implicit.** A comparison against a number is numeric, against
  a string lexical — `amount > 1000` just works, and numbers print correctly with
  no cast. A bare `sort col` auto-detects too: cells that are numbers sort
  numerically and first, the rest lexically (`col=n` / `col=s` force one mode).
  To pin a column explicitly, convert it in place: `add c = num(c)` (a non-number
  aborts) or `add c = str(c)`. Empty coerces to `0`; a non-numeric value where a
  number is required aborts the run.
- **`add`** computes columns: `add total = amount * qty`, and
  `add rate = amount - prev(amount)` for the step-to-step difference (0 on
  the first row, where a comparison that reads `prev()` is false). An `add`
  using `prev()`/`rownum()` runs ordered and single-threaded, so its output is
  identical at any `-n`; a pure `add` shards.

  When an `add` makes a new column, `prev()` of that column in the same `add`
  reads what the `add` wrote on the row before. On the first row it is empty,
  which counts as 0 in arithmetic. So `add total = prev(total) + amount` is a
  running sum. `add net = idle == "t" ? prev(net) + change : 0` is 0 on each
  row where `idle` is not `t`, and sums again from the next row. In an `add`
  that replaces a column, `prev()` of that column is an error.
- **File patterns.** A `join` or `from` file may be a pattern: `*` and `?`
  in its name, `{a,b}` and `{x..y}` (or a mix like `{1..3,7}`)
  anywhere. Each matched file is joined in, its non-key columns suffixed
  with what the pattern matched (none when its wildcards and braces matched
  empty text, as `pv*.csv` over `pv.csv`), so one stage does what a
  fragment per file did:

  ```sh
  csvm 'fn prep() { select value != "nan" | add diff = value - prev(value) }
        from (prep()) pv.{1..4}.csv on timestamp | fmt'
  # timestamp, value_1, diff_1, value_2, diff_2, ...
  ```

  `from` must be the first stage and names the input itself, so no input
  file is given; when it joins several files, `--header` and Parquet are
  refused (the files are CSV, each with its own header line). `-L`/`-R`
  written after a comma, before an item, apply to that item only; before
  the first item they are the command's own, for every item. Quote a path
  to take `{`, `*` or `?` literally.

### Long pipelines: script files

A long pipeline is hard to read as one quoted string. Put it in a file and
run it with `-f` (the input is then the positional argument — no `cat … |`):

```sh
csvm -f pipeline.csvm data.csv
```

```text
# pipeline.csvm — comments allowed
rename value=a
| select a > 1000
| join (rename value=b) b.csv on key
| add a_delta = a - prev(a)
| add b_delta = b - prev(b)
| color -g a b a_delta b_delta
| cols key a a_delta b b_delta
| fmt
```

A stage ends only at `|`, in a file as on the command line: a newline
counts as a space, so one stage may run over several lines, and `#` starts
a comment to the end of its line. When a `|` is left out, csvm reads the
next line as more of the stage before it. Usually that stage then fails,
and the error asks whether a `|` is missing before the command that starts
the next line. After `color` or `cols -v`, it can run with no error:
`color -g a` then `fmt` on the next line reads `fmt` as one more column to
colour, so the table is not aligned.

A `|` left out after `cols -v` is easy to miss, because `cols -v` ignores
any name it does not know. Take `cols -v c`, then `select a > 1` on the
next line, with no `|` between them. It runs with no error. csvm reads the
words of the `select` line as more columns for `cols -v` to drop. A word
that names a column drops that column, and so does a number (a column's
position). Any other word is ignored. The `select` never runs. On columns
`a,b,head`, `cols -v head` then `select zz > 1` outputs only `b`: the `1`
drops `a`, column 1. Check an old script that ends a line right after a
`cols -v` for a missing `|`.

## Examples

```sh
# keep three columns, in order
csvm 'cols id,region,amount' input.csv

# drop a column, write to a file
csvm -o out.csv 'cols -v flag' input.csv

# filter (numeric — no cast needed), then drop the filter column
csvm 'select flag == "t" && (amount > 0 || qty > 0) | cols -v flag' input.csv

# filter, then numeric reverse sort
csvm 'select amount > 0 | sort amount=nr' input.csv

# computed column, then a step-to-step delta
csvm 'add total = amount * qty | add total_delta = total - prev(total) | fmt' input.csv

# inner join on a key, then sort the result
csvm 'join prices.csv on sku | sort price=nr | head' sales.csv

# several files in one join — a trailing `on` is shared by every file
csvm 'join pv.csv, batt.csv on timestamp' grid.csv

# the same sub-pipeline over several files, columns suffixed by inverter
csvm 'from (cols timestamp,value) pv.{1..4}.csv on timestamp'

# a fragment factors repeated stages; called like name(args)
csvm 'fn prep(n) { rename value=n | cols -v metric }
prep(pv) | join (prep(grid)) grid.csv on timestamp' pv.csv

# per-column profile of every column, aligned
csvm 'stats | fmt' input.csv

# group-by: total and mean amount per region, biggest first
csvm 'agg sum(amount),mean(amount) by region | sort amount_sum=nr | fmt' sales.csv

# terminal histogram of a column's distribution (after a filter)
csvm 'select region == "EU" | graph hist amount -b 12' sales.csv

# horizontal bar chart of a total per group
csvm 'agg sum(amount) by region | graph bar region amount_sum' sales.csv

# braille line chart of two series over time
csvm 'graph line ts open,close -s 1.5' prices.csv

# where the points crowd: a 2-D histogram, each cell coloured by its count
csvm 'graph heatmap x y -r blue:red' points.csv

# the chart's own data as CSV, fed straight back into csvm
csvm 'graph hist amount -D' sales.csv | csvm 'select count > 100'

# write the chart as an SVG instead of drawing in the terminal
csvm 'graph hist amount -S' sales.csv -o amount.svg

# colour negative amounts red, aligned (a TTY, or --color always)
csvm 'color red amount < 0 | fmt' input.csv

# colour the rows where amount fell by more than 100 from the row above
csvm 'color red amount - prev(amount) < -100 | fmt' input.csv
```

`--explain` shows the compiled, resolved plan:

```
$ csvm --explain "add amount = num(amount) | select amount > 0 | sort amount=r | cols -v flag" input.csv
stage 1 (transform):
  1.1 add amount[3] = (num amount[3])
  1.2 select (> amount[3] 0 :num)
stage 2 (sort):
  2.1 sort amount[3] reverse numeric
stage 3 (transform):
  3.1 drop-cols -> keep positions [0, 1, 3]
```

## How it works

- **Parse once.** `parse.rs` turns the script into a plain-Rust `Plan` (a
  quote-aware stage/argument tokenizer plus a recursive-descent parser for the
  `select` and `add` expressions). The hot path runs the plan — no interpreter is
  retained.
- **Parallel by sharding.** With `-n N` over a seekable file, the data region is
  split into N line-aligned byte ranges and each worker reads and processes its
  own range — no central reader or channel. Shard outputs are concatenated in
  file order, so results are identical regardless of thread count. (stdin can't
  seek, so it streams.)
- **Zero-copy.** Fields are sliced straight out of the chunk buffer; only an
  unescaped `""` or a parsed number allocates.
- **Sort runs in parallel and scales past memory.** `sort` farms input blocks to
  `-n` workers that parse, serialize each row once, compute an order-preserving
  key, and sort their block into a run (kept in memory, or spilled to a temp file
  past `--sort-buffer`). Groups of runs are merged in parallel (multi-level, so
  huge inputs stay file-descriptor-bounded), then a binary-heap k-way merge
  copies the already-serialized line bytes out in order.
- **Embeddable.** `csvm::embed::run(script, path)` runs a script over a CSV
  file, or a Parquet file in a build with the `parquet` feature, from another
  Rust program and returns typed columns.

## Benchmarking

`examples/gen_csv.rs` generates a deterministic 10-column CSV (same row count ⇒
same bytes), so benchmarks are reproducible:

```sh
cargo run --release --example gen_csv -- 3000000 /tmp/huge.csv   # ~151 MB
time ./target/release/csvm -n 8 \
  "select flag == 't' && amount > 50000 && status =~ '^a' | cols id,region,amount" /tmp/huge.csv
```

For repeatable in-process microbenchmarks, `cargo bench` runs a
[criterion](https://github.com/bheisler/criterion.rs) suite (`benches/pipeline.rs`)
over an in-memory dataset — parse, projection, filtering, conversion, sorting,
and alignment — reporting per-operation throughput.

## CSV details

- `,`-separated, `"`-quoted fields; `""` is an escaped quote; quoted fields may
  contain commas. LF and CRLF line endings; trailing newline optional.
- **RFC 4180-conformant with one deviation:** a row is a line, so **fields may
  not contain embedded newlines** (this is what lets the input be chunked and
  sharded in parallel). `tests/csv_conformance.rs` checks field-for-field
  agreement with the `csv` crate on well-formed input and pins the deviation.
- UTF-8 in and out. On output, a field is quoted only if it contains a comma,
  quote, or carriage return.

## Roadmap

The pipe language is built to grow. Terminal-native charts ship today
(`graph hist/bar/spark/scatter/line/heatmap`, with `-S` SVG export), as do
conditional colouring (`color`) and Parquet input. Planned: Parquet projection
push-down and write, JSON-lines output, and PNG chart export. See `todo.org` for
design notes.

## License

MIT.
