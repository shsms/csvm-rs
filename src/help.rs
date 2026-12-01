//! Help text — a single registry that drives the overview (`--help` / `csvm
//! help`), per-command help (`csvm help CMD`), and topic pages (`csvm help
//! colors`). Keeping one source of truth (rather than a hand-maintained usage
//! string beside the parser) is what stops the help from drifting out of sync
//! with the commands; a test cross-checks it against the parser's command list.

use crate::error::did_you_mean;

/// Help for one command. `synopsis` lists its forms; `detail` is a short
/// paragraph; `examples` are full `csvm '…'` invocations.
pub struct CmdHelp {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub summary: &'static str,
    pub synopsis: &'static [&'static str],
    pub detail: &'static str,
    pub examples: &'static [&'static str],
    pub flags: &'static [Flag],
}

/// One flag the command's parser accepts. `names` holds every spelling
/// (short and long); `help` is a few plain words describing it, for a
/// completion item's note.
pub struct Flag {
    pub names: &'static [&'static str],
    pub help: &'static str,
}

/// A concept page that isn't a single command (operators, colours, …).
pub struct Topic {
    pub name: &'static str,
    pub summary: &'static str,
    pub body: &'static str,
}

/// The synopsis line(s) shown on usage errors and atop the overview.
pub fn usage_line() -> &'static str {
    "usage: csvm [OPTIONS] SCRIPT [INPUT]\n       csvm [OPTIONS] -f FILE [INPUT]"
}

const HEADER: &str = "  SCRIPT   pipe-syntax pipeline; quote it so the shell keeps | > and spaces.
           A stage ends only at |; a newline counts as a space
  INPUT    input CSV (default: stdin; '-' is stdin, none with a `from` stage);
           first line is the header

options (--flag VALUE or --flag=VALUE):
  -o, --output FILE    write to FILE (default: stdout)
  -f, --file FILE      read the pipeline from FILE instead of SCRIPT
      --header NAMES   input has no header line; NAMES (a,b,c) name its columns,
                       and `-` auto-names them c1, c2, ...
      --format FMT     input format: csv (default) | parquet (auto by extension;
                       parquet needs a build with --features parquet)
  -n, --threads N      worker threads, at most 1024 (default: the core count;
                       -n 1 = serial; results are the same at any -n)
  -t, --temp-dir DIR   directory for sort spill files (default: system temp)
      --chunk-size SZ  input read chunk; K/M/G suffix ok (default: 1M)
      --sort-buffer SZ in-memory budget before sort spills; K/M/G (default: 256M;
                       also caps sort workers at SZ / 4M)
      --color WHEN     auto (a TTY, not TERM=dumb) | always | never
      --no-pager       never page; by default a terminal's fmt table, chart, help
                       or --explain goes through $CSVM_PAGER, else $PAGER, else
                       less (either variable set to cat or empty turns it off)
      --no-progress    never show the progress line a run past 1s draws on stderr
                       (on a terminal, when output goes to a file or waits for
                       the run, and the input is not typed in)
      --explain        print the compiled plan and exit
      --inkline-mode   answer inkline's requests on stdin (alone)
  -h, --help           show this help
  -V, --version        print version and exit";

const EXAMPLES: &str = "\
examples:
  csvm 'select flag == \"t\" && amount > 1000 | cols id,amount' data.csv
  csvm 'sort score=nr | head 5 | fmt' data.csv
  csvm 'stats | sort mean=nr | fmt' data.csv
  csvm 'join prices.csv on sku | select qty > 0' sales.csv";

/// Render help for `topic`: `None` is the overview; a command name/alias or a
/// topic name is its detail page; anything else is an error with a near-match
/// hint (suitable for printing to stderr).
pub fn render(topic: Option<&str>) -> Result<String, String> {
    match topic {
        None => Ok(overview()),
        Some(t) => find_command(t)
            .map(render_command)
            .or_else(|| find_topic(t).map(render_topic))
            .ok_or_else(|| unknown(t)),
    }
}

/// The full `--help` / `csvm help` text: usage, options, the command list and
/// topics (generated from the registry), and examples.
pub fn overview() -> String {
    let width = COMMANDS.iter().map(|c| c.name.len()).max().unwrap_or(0);
    let mut commands = String::from("commands (chain with |; `csvm help CMD` for detail):\n");
    for c in COMMANDS {
        let alias = if c.aliases.is_empty() {
            String::new()
        } else {
            format!("  (alias: {})", c.aliases.join(", "))
        };
        commands.push_str(&format!(
            "  {:<width$}  {}{}\n",
            c.name,
            c.summary,
            alias,
            width = width
        ));
    }
    let topics: Vec<&str> = TOPICS.iter().map(|t| t.name).collect();
    format!(
        "{}\n\n{}\n\n{}\ntopics ({}): see `csvm help TOPIC`\n\n{}",
        usage_line(),
        HEADER,
        commands,
        topics.join(", "),
        EXAMPLES
    )
}

fn render_command(c: &CmdHelp) -> String {
    let mut out = format!("  {} — {}", c.name, c.summary);
    if !c.aliases.is_empty() {
        out.push_str(&format!("  (alias: {})", c.aliases.join(", ")));
    }
    out.push_str("\n\nforms:\n");
    for form in c.synopsis {
        out.push_str(&format!("  {form}\n"));
    }
    if !c.detail.is_empty() {
        out.push_str(&format!("\n{}\n", c.detail));
    }
    if !c.examples.is_empty() {
        out.push_str("\nexamples:\n");
        for ex in c.examples {
            out.push_str(&format!("  {ex}\n"));
        }
    }
    out.trim_end().to_string()
}

fn render_topic(t: &Topic) -> String {
    format!("  {} — {}\n\n{}", t.name, t.summary, t.body)
}

pub(crate) fn find_command(name: &str) -> Option<&'static CmdHelp> {
    COMMANDS
        .iter()
        .find(|c| c.name == name || c.aliases.contains(&name))
}

fn find_topic(name: &str) -> Option<&'static Topic> {
    TOPICS.iter().find(|t| t.name == name)
}

/// Message for an unknown `csvm help` topic: the pointer for a removed
/// command, else a near-match suggestion.
fn unknown(t: &str) -> String {
    if let Some(e) = crate::parse::removed(t, "") {
        return e.to_string();
    }
    let mut names: Vec<&str> = Vec::new();
    for c in COMMANDS {
        names.push(c.name);
        names.extend(c.aliases.iter().copied());
    }
    names.extend(TOPICS.iter().map(|t| t.name));
    let hint = match did_you_mean(t, &names) {
        Some(s) => format!(" (did you mean `{s}`?)"),
        None => String::new(),
    };
    format!("no help for `{t}`{hint}\nrun `csvm help` for the list of commands and topics")
}

pub const COMMANDS: &[CmdHelp] = &[
    CmdHelp {
        name: "cols",
        aliases: &[],
        summary: "keep or drop columns",
        synopsis: &[
            "cols A,B,C      keep these columns, in this order",
            "cols -v A,B     keep everything except these",
            "cols 1,3 2-4    columns by 1-based position; N-M is a range",
            "cols A:D        a range between any two columns (names or positions)",
        ],
        detail: "Reorders to the listed order. Names may be comma- or space-separated; \
backtick-quote a name containing a comma or space, e.g. `cols `first, last`,age`. A bare \
integer that is not a column name is a 1-based position (handy with --header -'s c1, c2, …), \
and that works wherever a column is named — sort, agg, stats, add's target — not just \
here. Inside an \
expression a bare integer is a number literal, so backtick it there: select `3` > 0. A range \
expands in header order; an exact column name always wins over a position or range reading. \
In `cols -v` an unknown name is ignored, but a bad position or range is an error.",
        examples: &[
            "csvm 'cols id,amount' data.csv",
            "csvm 'cols -v notes' data.csv",
            "csvm --header - 'cols 2-4 | sort 1=n' data.csv",
        ],
        flags: &[Flag {
            names: &["-v"],
            help: "keep everything except these",
        }],
    },
    CmdHelp {
        name: "select",
        aliases: &[],
        summary: "keep or drop matching rows",
        synopsis: &[
            "select EXPR            keep rows where EXPR is true",
            "select -v EXPR         drop rows where EXPR is true",
            "select -B N -A M EXPR  also keep N rows before and M after each match",
        ],
        detail: "EXPR is a bare infix expression (quote only string literals, not the whole \
expression). See `csvm help operators` for the full operator set. Comparison operands are full \
value expressions — arithmetic, functions (see `csvm help expr`), parenthesized booleans \
(compared as t/f), prev(col), rownum() — not just columns and literals; a stateful comparison \
(prev/rownum) makes the run single-threaded and in input order, and one that reads prev() \
is false on the first row. A comparison is numeric \
against a statically numeric side (a number literal, arithmetic, a numeric function such as \
num(), a column typed numeric by add), lexical against a statically string side (a string \
literal, ++ concat, a bool, str(), a column typed text by add); an ordering (< > <= >=) \
between two untyped operands auto-detects per row \
(numeric when both sides parse as numbers, else lexical), while == / != between untyped \
operands stay lexical. With -B N / -A M (also written -BN / -AM), like grep's, each match \
also keeps up to N rows before it and M after it, as they reach the select; windows that \
overlap keep each row once, in order, and with -v the rows kept are those around the rows \
that do not match. It runs single-threaded, in the order rows reach it, and prev() inside it reads \
every row reaching the select, shown or not.",
        examples: &[
            "csvm 'select amount > 1000 && flag == \"t\"' data.csv",
            "csvm 'select price * qty >= 1000' data.csv",
            "csvm 'select name =~ \"^A\"' data.csv",
            "csvm 'add d = value - prev(value) | select -B1 d > 10000 | fmt' data.csv",
        ],
        flags: &[
            Flag {
                names: &["-v"],
                help: "drop rows where EXPR is true",
            },
            Flag {
                names: &["-B"],
                help: "also keep N rows before each match",
            },
            Flag {
                names: &["-A"],
                help: "also keep M rows after each match",
            },
        ],
    },
    CmdHelp {
        name: "sort",
        aliases: &[],
        summary: "stable multi-key sort",
        synopsis: &[
            "sort COL ...           sort by each column (auto: numbers numerically, then text)",
            "sort COL=nr ...        flags: n numeric, s lexical (string), r reverse",
        ],
        detail: "Keys are applied left to right; the sort is stable. A bare column auto-detects per \
cell: cells that parse as numbers order numerically and come first (a blank reads as 0, as in \
select), the rest follow lexically — so an all-numeric column sorts numerically with no flag, \
and a mixed one never aborts. NaN and inf are numbers, as for num(). =n forces numeric (a \
non-number aborts), =s forces lexical; a column typed by add (`add c = num(c)`, `str()`) \
defaults to the matching mode. See `csvm help types`.",
        examples: &["csvm 'sort region score=nr' data.csv"],
        flags: &[],
    },
    CmdHelp {
        name: "head",
        aliases: &[],
        summary: "keep the first N rows",
        synopsis: &[
            "head [N]        first N rows (default 10; also -n N, -nN, --lines N)",
            "head -n -N      keep all but the last N rows",
        ],
        detail: "Streams and stops early when there is no sort before it.",
        examples: &["csvm 'sort score=nr | head 5' data.csv"],
        flags: &[Flag {
            names: &["-n", "--lines"],
            help: "first N rows",
        }],
    },
    CmdHelp {
        name: "tail",
        aliases: &[],
        summary: "keep the last N rows",
        synopsis: &[
            "tail [N]        last N rows (default 10; same count spellings as head)",
            "tail +N         from row N on (skips the first N-1; also -n +N)",
        ],
        detail: "tail N is blocking: it buffers the tail, so the plan reads all input. \
tail +N streams, and stops early with a head after it.",
        examples: &["csvm 'tail 20' data.csv", "csvm 'tail +2' data.csv"],
        flags: &[Flag {
            names: &["-n", "--lines"],
            help: "last N rows",
        }],
    },
    CmdHelp {
        name: "uniq",
        aliases: &[],
        summary: "drop duplicate rows, keep the first",
        synopsis: &[
            "uniq            dedup whole rows",
            "uniq COLS       dedup by these key columns",
        ],
        detail: "Global (not adjacent-only like Unix uniq), so the input need not be pre-sorted.",
        examples: &["csvm 'uniq email' contacts.csv"],
        flags: &[],
    },
    CmdHelp {
        name: "stats",
        aliases: &[],
        summary: "per-column summary statistics",
        synopsis: &[
            "stats           profile every column",
            "stats COLS      profile just these columns",
        ],
        detail: "Reduces the input to one row per column: field, count, empty, min, max, sum, \
mean, stddev. min/max are numeric for numeric columns, lexical for text; sum/mean/stddev are \
numeric-only. Composes with sort/head/fmt after it.",
        examples: &["csvm 'stats | sort mean=nr | fmt' data.csv"],
        flags: &[],
    },
    CmdHelp {
        name: "agg",
        aliases: &[],
        summary: "aggregate rows per group",
        synopsis: &[
            "agg [NAME=]FN(col),... [by COLS]",
            "  FN: count count_distinct sum min max mean stddev   (count alone counts rows)",
            "  NAME=: name the output column (default col_func, e.g. amount_sum)",
            "  by COLS: the group keys; without it, one global row",
        ],
        detail: "Reduces to one row per key: the key columns then one column per aggregate. \
count(col) and count_distinct(col) skip empty cells, and count_distinct tells values apart \
by their output text (like a `by` key); sum/mean/stddev are blank for a non-numeric column.",
        examples: &[
            "csvm 'agg count, mean(amount) by region | fmt' sales.csv",
            "csvm 'agg total=sum(amount) by region,product' sales.csv",
        ],
        flags: &[],
    },
    CmdHelp {
        name: "graph",
        aliases: &[],
        summary: "draw a terminal chart (sink)",
        synopsis: &[
            "graph hist COL              distribution of a numeric column",
            "graph bar LABEL V[,V2…]     one bar per row and value column (use after group-by)",
            "graph spark COL             one-line sparkline of a column",
            "graph scatter X Y[,Y2…]     points on a braille canvas",
            "graph line X Y[,Y2…]        connected points (multi-series)",
            "graph heatmap X Y           2-D histogram, shaded by count",
            "graph X Y[,Y2…]  graph COL  no type: a line chart, or a histogram of one column",
            "  size:   -W/--width N  -H/--height N  -s/--scale F  -A/--ascii",
            "  axes:   -x/--xrange lo:hi  -y/--yrange lo:hi  -l/--log  --xlabel T  --ylabel T",
            "  other:  -b/--bins N  -t/--title T  -r/--ramp lo:hi  -c/--color-by COL",
            "  output: -D/--data  -S/--svg",
        ],
        detail: "A sink: draws a chart from the columns reaching it instead of emitting CSV, so \
it must be the last command. Cells that are not numbers are dropped from the plot and counted \
in a note under it. The chart is as wide as the terminal (80 columns when the output is not a \
terminal) and 15 rows tall; -s multiplies that default, and -W and -H set an exact size (never \
smaller than 16 wide and 2 high, and never larger than 4096). -D and -S are output rather than \
a picture in this window, so they never follow the terminal: they size from -W and -H, else the \
80-by-15 default. -A draws with plain ASCII, for a terminal without block glyphs.\n\n\
-l puts the value axis on a log10 scale: that axis is y for scatter, line and spark, the bar \
length for bar, and the count for hist and heatmap. -y ranges that same axis, except on a \
heatmap, where it ranges the y bins rather than the count; hist takes no -y, and its -x sets \
the span the bins cover. A range is the axis, so a value outside -x or -y is dropped and \
counted (`clipped N out of range`) — except a bar, which draws to the edge and still prints \
its real value. On spark, scatter and line, -l drops the values that are not positive (counted \
too); on hist and heatmap it draws a count as log10(count+1). -b sets the bin count: the bins \
of a hist (Sturges' rule when -b is absent) and an N×N grid for a heatmap, up to 4096; the \
other kinds ignore it. A heatmap's grid is capped to what draws it: the canvas in the \
terminal, the plot area's pixels in an SVG (so a cell is never smaller than a pixel). A grid \
cut down to fit is reported as `grid capped to CxR`; -D draws nothing, so it keeps the whole \
-b.\n\n\
-D writes the chart's own data as CSV instead of drawing it: hist bin edges, the bar labels \
and values, the spark's buckets (as many as the chart is wide, so -W pins the row count), the \
plotted points, or the heatmap's cell corners and counts. -S emits an SVG document to the output instead of a terminal chart, so -D and -S are \
exclusive. -r colours by value: in the terminal (with --color) it paints hist bars by count, \
spark cells and single-series bars by value, and a one-y-series scatter or line by how many \
points share a cell; an SVG always has colour, and takes the ramp for hist, a single-series \
bar, and heatmap. -c COL colours a scatter's or line's points by a third column's value — an \
SVG scatter too — and wins over -r's density when both are given. A heatmap counts the points \
in each cell of a grid and shades them by that count: along the ramp with colour on, over five \
block shades without. bar draws at most 50 labels (-D writes them all), and takes -r only \
with one value column; scatter and line take several y-series, drawn in distinct colours with \
a legend when --color is on. A timestamp x is plotted on a true \
time axis; any other non-numeric x plots by row order.",
        examples: &[
            "csvm 'select region == \"EU\" | graph hist amount' sales.csv",
            "csvm 'agg sum(amount) by region | graph bar region amount_sum' sales.csv",
            "csvm 'graph line ts open,close -s 1.5' prices.csv",
            "csvm 'graph heatmap x y -r blue:red' points.csv",
            "csvm 'graph hist amount -D' sales.csv | csvm 'select count > 100'",
            "csvm 'graph hist amount -S' data.csv -o chart.svg",
        ],
        flags: &[
            Flag {
                names: &["-W", "--width"],
                help: "chart width in cells",
            },
            Flag {
                names: &["-H", "--height"],
                help: "chart height in cells",
            },
            Flag {
                names: &["-s", "--scale"],
                help: "multiply the default size",
            },
            Flag {
                names: &["-A", "--ascii"],
                help: "draw with plain ascii glyphs",
            },
            Flag {
                names: &["-x", "--xrange"],
                help: "clip and scale the x axis to lo:hi",
            },
            Flag {
                names: &["-y", "--yrange"],
                help: "clip and scale the y axis to lo:hi",
            },
            Flag {
                names: &["-l", "--log"],
                help: "log10 scale the value axis",
            },
            Flag {
                names: &["--xlabel"],
                help: "label the x axis",
            },
            Flag {
                names: &["--ylabel"],
                help: "label the y axis",
            },
            Flag {
                names: &["-b", "--bins"],
                help: "set the bin or grid count",
            },
            Flag {
                names: &["-t", "--title"],
                help: "set the chart title",
            },
            Flag {
                names: &["-r", "--ramp"],
                help: "colour by value along a ramp",
            },
            Flag {
                names: &["-c", "--color-by"],
                help: "colour points by a column's value",
            },
            Flag {
                names: &["-D", "--data"],
                help: "write the chart's data as csv",
            },
            Flag {
                names: &["-S", "--svg"],
                help: "emit an svg instead of a terminal chart",
            },
        ],
    },
    CmdHelp {
        name: "fn",
        aliases: &[],
        summary: "define a reusable pipeline fragment",
        synopsis: &[
            "fn NAME(PARAM[, PARAM...]) { STAGES }   (definitions come before the first stage)",
            "  call: NAME(ARG[, ARG...]), as a stage of its own",
        ],
        detail: "A fragment is a reusable run of stages. A call is a stage that is exactly \
NAME(args); the arguments substitute into the body by name (whole identifiers, outside \
quotes), so column names, file names, and expression operands all parameterize. Fragments \
may call other fragments. A fragment cannot be called inside an expression — compute into \
a column with add first.",
        examples: &[
            "csvm 'fn prep(n) { rename value=n | cols -v metric }\nprep(pv) | join (prep(q)) r.csv on ts' data.csv",
        ],
        flags: &[],
    },
    CmdHelp {
        name: "from",
        aliases: &[],
        summary: "read the named files as the input, joined on keys",
        synopsis: &[
            "from [(SUB)] FILE                 the input is FILE, run through SUB",
            "from [FLAGS] ITEM[, ITEM...] on KEYS   join the files; the first is the left",
            "  ITEM: [-L S] [-R S] [(SUB)] FILE    (FLAGS and KEYS as for join)",
        ],
        detail: "from names the script's input, so it must be the first stage and no input file \
may be given. One FILE with no `on` is that file as the input, as if given on the command line, \
run through its (SUB). Several files are joined on KEYS, left to right, the first being the left \
side; `on` is then required. A FILE may be a pattern: * and ? in its name, {a,b} and {x..y} (or \
a mix like {1..3,7}) anywhere. Each matched file's non-key columns are suffixed _PART, PART being \
what the pattern matched (several parts joined with _; none when its wildcards and braces matched \
empty text, as pv*.csv over pv.csv), even when it matches one file; a (SUB) \
runs on every file its pattern matches. * takes files in natural order (9 before 10), braces in \
the order written, and each brace file must exist. Quote a path to take it literally.",
        examples: &[
            "csvm 'from (select v != \"nan\") pv.{1..4}.csv on timestamp | fmt'",
            "csvm 'from data.csv | stats'",
        ],
        flags: &[
            Flag {
                names: &["-l", "--left"],
                help: "keep every left row, matched or not",
            },
            Flag {
                names: &["-r", "--right"],
                help: "keep every right row, matched or not",
            },
            Flag {
                names: &["-F", "--full"],
                help: "keep every row from both sides",
            },
            Flag {
                names: &["--inner"],
                help: "keep only matching rows (default)",
            },
            Flag {
                names: &["-L", "--lsuffix"],
                help: "suffix a clashing left column",
            },
            Flag {
                names: &["-R", "--rsuffix"],
                help: "suffix a clashing right column",
            },
        ],
    },
    CmdHelp {
        name: "join",
        aliases: &[],
        summary: "merge one or more CSVs by key",
        synopsis: &[
            "join [FLAGS] ITEM[, ITEM...]      ITEM: [-L S] [-R S] [(SUB)] FILE [on KEYS]",
            "  FLAGS: -l/--left  -r/--right  -F/--full   (inner by default)",
            "         -L/--lsuffix S  -R/--rsuffix S   (suffix clashing columns)",
            "  KEYS:  name  or  lname=rname,  comma-separated for composite keys",
            "         every item has its own `on`, or one trailing `on` shared by all",
        ],
        detail: "Each FILE (a right side) is loaded fully and probed by the streamed left side, so \
make it the smaller one. (SUB) is an optional csvm sub-pipeline run over its FILE first. Several \
items join left to right, exactly like chaining one join per file. Quote a file path that \
contains a comma. After an `on`, a keyless entry reads as another key column — so a file \
missing its own `on` fails at resolve, with a hint. Output is the left columns \
plus each right's non-key columns; a clashing right name is suffixed _r. -L/-R after a comma, \
before an item, apply to it alone; before the first item they are the command's own. FILE \
may be a pattern — * and ? in its name, {a,b} and {x..y} anywhere — joining each matched \
file, its non-key columns suffixed _PART, PART being what the pattern matched (several parts \
joined with _; none when its wildcards and braces matched empty text). Quote a path to take \
it literally.",
        examples: &[
            "csvm 'join prices.csv on sku' sales.csv",
            "csvm 'join (cols ts,v) pv.{1..3}.csv on ts' load.csv",
            "csvm 'join -l (cols sku,price) prices.csv on sku=item' sales.csv",
            "csvm 'join pv.csv, batt.csv on timestamp' grid.csv",
        ],
        flags: &[
            Flag {
                names: &["-l", "--left"],
                help: "keep every left row, matched or not",
            },
            Flag {
                names: &["-r", "--right"],
                help: "keep every right row, matched or not",
            },
            Flag {
                names: &["-F", "--full"],
                help: "keep every row from both sides",
            },
            Flag {
                names: &["--inner"],
                help: "keep only matching rows (default)",
            },
            Flag {
                names: &["-L", "--lsuffix"],
                help: "suffix a clashing left column",
            },
            Flag {
                names: &["-R", "--rsuffix"],
                help: "suffix a clashing right column",
            },
        ],
    },
    CmdHelp {
        name: "rename",
        aliases: &[],
        summary: "rename columns (header only)",
        synopsis: &["rename OLD=NEW ...     rename one or more columns"],
        detail: "A header-only change; row data is untouched.",
        examples: &["csvm 'rename qty=quantity,amt=amount' data.csv"],
        flags: &[],
    },
    CmdHelp {
        name: "add",
        aliases: &[],
        summary: "append a computed column",
        synopsis: &[
            "add NAME = EXPR append a column, or replace NAME in place if it exists",
            "                (NAME may also be a 1-based position of an existing column;",
            "                in EXPR a bare integer is a number, so backtick a position",
            "                there: add 2 = num(`2`))",
        ],
        detail: "EXPR is a value expression over the row: arithmetic (+ - * / %, parens), \
string concat with ++, the functions round/floor/ceil/abs/int/sqrt/pow/exp/log/log10/log2/\
sign/min/max/len/upper/lower/trim/coalesce/num/str/epoch, a ternary TEST ? A : B, and constants. \
prev(col) is col's value in the previous row \
(the current cell on the first row, so a delta is 0 there) and rownum() is the 1-based row \
index — both make the run single-threaded and in input order. A bare comparison yields t/f \
(f on the first row when it reads prev()). \
Arithmetic on a non-number, or divide/modulo by zero, aborts the run. See `csvm help expr`.\n\n\
When add appends a new column NAME, prev(NAME) in that add reads what the add wrote on the \
previous row. On the first row it is empty, which counts as 0 in arithmetic. So \
`add total = prev(total) + amount` is a running sum. When NAME already exists, prev(NAME) in \
the add that replaces it is an error: write to a new column instead.",
        examples: &[
            "csvm 'add rate = amount - prev(amount)' data.csv",
            "csvm 'add total = price * qty | add tier = total > 1000 ? \"big\" : \"small\"' data.csv",
        ],
        flags: &[],
    },
    CmdHelp {
        name: "color",
        aliases: &["colour"],
        summary: "colourise output",
        synopsis: &[
            "color COLOUR EXPR            paint the whole row where EXPR is true",
            "color -c COL COLOUR EXPR     paint only COL's cell",
            "color -g COLS [RAMP] [LO HI] gradient each COL by value (RAMP is lo:hi)",
        ],
        detail: "Rules render when output is a terminal (or with --color always); most useful \
with fmt. The predicate forms take a full colour spec (bg:, attributes, + to combine). \
EXPR is a select expression; in it prev(col) and rownum() read the output rows, wherever \
color is in the script. A gradient is narrower: RAMP is two plain colour names, it paints \
the foreground only, defaults to green:red, and its range defaults to the column's min/max. \
See `csvm help colors`.",
        examples: &[
            "csvm 'color red amount < 0 | fmt' data.csv",
            "csvm 'color red amount - prev(amount) < -100 | fmt' data.csv",
            "csvm 'color -g amount green:red 0 5000 | fmt' data.csv",
        ],
        flags: &[
            Flag {
                names: &["-c"],
                help: "paint only one column's cell",
            },
            Flag {
                names: &["-g"],
                help: "paint a gradient by value",
            },
        ],
    },
    CmdHelp {
        name: "fmt",
        aliases: &[],
        summary: "whitespace-align the table",
        synopsis: &[
            "fmt             align columns like `column -t`",
            "fmt -s          …and shade every other row (--stripes)",
            "fmt -p N        show at most N decimals, not 6 (--precision)",
            "fmt -f          show every digit of a number (--full)",
            "fmt -h          show 1234567 as 1.23M (--human)",
        ],
        detail: "All-numeric columns are right-justified; text columns left-justified. Applied to \
the final output, so it composes after everything else. With colour on (see --color) the \
header row is bold. Shown on a terminal with no pager \
(--no-pager), text columns are cut with … so each line fits the window; numbers are never cut. \
With colour on, a cell holding an http:// or https:// address is a link the terminal can \
open (only on the terminal, and through a pager only when it is less 581 or later). With -s, \
on a terminal with colour, the first data row and every other one after it are shaded a \
little off the terminal's background (asked of the terminal, else read from $COLORFGBG). \
In a column of numbers, a number with more than 6 decimals (N with -p N) is rounded to at \
most that many, its trailing zeros dropped; one with no more shows as written, and so does \
one with an exponent, like 1e5, unless rounding changes it (1e-7 shows 0). A half \
rounds away from zero in a number with no exponent and up to 15 significant digits (zeros \
at the end not counted); any other rounds as its float does (with -p 2, 2.675 shows 2.68 \
but 2.675e0 shows 2.67). With -h, a number whose absolute value is 1000 or more once \
rounded shows 3 significant digits and a k, M, G, T, P or E suffix, for powers of 1000 \
(past E, an exponent: 1.23e300). Flags combine, as in fmt -s -h; -f and -p don't.",
        examples: &[
            "csvm 'stats | fmt' data.csv",
            "csvm 'stats | fmt -h -p 2' data.csv",
        ],
        flags: &[
            Flag {
                names: &["-s", "--stripes"],
                help: "shade every other row",
            },
            Flag {
                names: &["-p", "--precision"],
                help: "show at most N decimals, not 6",
            },
            Flag {
                names: &["-f", "--full"],
                help: "show every digit of a number",
            },
            Flag {
                names: &["-h", "--human"],
                help: "show 1234567 as 1.23M",
            },
        ],
    },
];

pub const TOPICS: &[Topic] = &[
    Topic {
        name: "operators",
        summary: "select / color expression operators",
        body: "  comparisons:  == (or =)  !=  <  >  <=  >=\n  \
substring:    ^= (begins)  *= (contains)  $= (ends)   — literal, no escaping\n  \
regex:        =~  !~        (Rust regex syntax)\n  \
logic:        &&  ||  !  ()         (&& and || short-circuit)\n  \
operands:     bare word = column; 3.14 = number; 'txt'/\"txt\" = string;\n               \
`name with spaces` = backtick-quoted column;\n               \
any value expression: arithmetic, functions, (bool) as t/f,\n               \
prev(col), rownum()   (see `csvm help expr`)\n  \
comment:      # to end of line (outside quotes)\n\n\
Compare mode: numeric with a statically numeric side (number literal, arithmetic,\n\
numeric function, num()); lexical with a statically string side (string literal,\n\
++ concat, bool, str()). Two untyped operands: an ordering (< > <= >=)\n\
auto-detects per row (numeric if both cells are numbers, else lexical); == / != stay\n\
lexical.",
    },
    Topic {
        name: "colors",
        summary: "colour names and attributes for `color`",
        body: "  names:       black red green yellow blue magenta cyan white gray (grey)\n  \
foreground:  NAME              e.g. red\n  \
background:  bg:NAME           e.g. bg:red\n  \
attributes:  bold  dim  underline\n  \
combine:     join parts with +  e.g. bold+red, white+bg:red, underline+bg:blue\n\n\
The combine / bg / attribute forms above are for the PREDICATE rules — \
`color COLOUR EXPR` and `color -c COL COLOUR EXPR`. A GRADIENT (`color -g COL \
lo:hi`) is narrower: lo and hi are two plain colour names (no +, bg, or \
attributes) and it colours the foreground only; the ramp defaults to green:red.\n\n\
A named colour in a predicate rule is the terminal's own, so it follows your theme. \
Gradients are exact colours: 24-bit when COLORTERM is truecolor or 24bit, else the \
nearest of the 256-colour palette (set COLORTERM=truecolor to force 24-bit).\n\n\
Emission is gated by --color auto|always|never (auto = only when stdout is a TTY and \
TERM is not dumb); NO_COLOR and CLICOLOR_FORCE are honoured under auto.",
    },
    Topic {
        name: "expr",
        summary: "value expressions for `add`",
        body: "  arithmetic:  + - * / %  and parens   (numeric; coerces operands)\n  \
unary minus: -x\n  \
numbers:     as in a cell: 1.5  .5  1e-3  inf  NaN   (backtick a column named inf)\n  \
concat:      a ++ b ++ c        (string; never use + for text)\n  \
ternary:     TEST ? A : B        (TEST is a select-style comparison)\n  \
boolean:     a bare comparison yields t / f\n  \
functions:   round floor ceil abs int sign   (numeric, 1 arg)\n               \
sqrt exp log log10 log2  (numeric, 1 arg; IEEE at domain edges,\n                                        \
e.g. sqrt(-1) = NaN — no abort)\n               \
pow             (numeric, 2 args)\n               \
min max         (numeric, 1+ args)\n               \
len             (length of text)\n               \
upper lower trim (text, 1 arg)\n               \
coalesce        (first non-empty, 1+ args)\n               \
num str         (casts, 1 arg: num aborts on a non-number and types the\n                                        \
result numeric; str formats a number as on output and types it text)\n               \
epoch           (1 arg: a yyyy-mm-dd date, optionally with a time\n                                        \
that may carry a zone, as seconds since\n                                        \
1970-01-01 UTC; no zone is UTC;\n                                        \
other text, even empty, aborts)\n  \
cross-row:   prev(col)   col in the previous row (current cell on row 1);\n                           \
for a new column in `add NAME = ...`, prev(NAME) is\n                           \
what that add wrote on the previous row (empty on row 1)\n               \
rownum()    1-based row index\n\n\
The same value grammar works as a comparison operand in select / ternary tests, \
so `select price * qty >= 30`, `abs(x) > 1`, and `(a >= 0) == (b >= 0)` all parse. \
In add and select, prev() / rownum() make the run single-threaded and in input order; in a \
color condition they read the output rows and do not change the run. \
Row 1 has no previous row, so a comparison that reads prev() is false there \
(`select x == prev(x)` drops row 1), while prev() as a value is the current cell \
(empty for prev(NAME) in the add that appends NAME). \
Divide/modulo by zero, or arithmetic on a non-number, aborts the run. \
If NAME already exists, add replaces it in place; otherwise it is appended (a bare integer \
NAME is a 1-based position and must be in range, see `csvm help add`).",
    },
    Topic {
        name: "types",
        summary: "numeric vs string handling (conversions are implicit)",
        body: "Columns are untyped by default and every conversion is implicit. A comparison \
(select / color predicate) is numeric if either side is statically numeric (a number literal, \
arithmetic, a numeric function, num()); else lexical if either side is statically string (a \
string literal, ++ concat, a bool, str()); else two untyped operands auto-detect per row for \
an ordering (< > <= >=) — numeric if both sides parse as numbers, else lexical — while == / != \
stay lexical. A numeric side thus wins over a string side. To pin a column, convert it in \
place: `add c = num(c)` makes c numeric (a non-number aborts) and `add c = str(c)` makes it \
text; a column added by `add` carries its expression's static type — including one inherited \
from a typed column or from a ternary whose branches agree — so later comparisons against it \
behave the same as against the expression itself, and the pin follows the column by position \
through a rename, a cols reorder, or an agg key. Sort follows the same idea per key: a bare \
`sort col` \
auto-detects per cell (numbers numerically and first, then text lexically; a blank reads as 0, \
as in select), =n or a numeric column forces numeric, =s or a text column forces lexical. Empty \
cells coerce to 0 in \
numeric context; a non-numeric cell in a strictly-numeric \
op aborts the run (auto falls back to lexical instead). Numbers always serialize correctly on \
output — no str() needed just to print.",
    },
    Topic {
        name: "sizes",
        summary: "K/M/G suffixes for --chunk-size and --sort-buffer",
        body: "Size options accept a plain integer or a binary suffix: K = 1024, M = 1024², \
G = 1024³ (case-insensitive). E.g. --chunk-size 8M, --sort-buffer 1G. A non-positive value \
falls back to the default.",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    /// The help registry and the parser's command list must stay in lockstep:
    /// every command the parser knows has help, and every documented command is
    /// a real command. This is the guard against the help drifting out of sync.
    #[test]
    fn help_matches_parser_commands() {
        for &cmd in crate::parse::COMMANDS {
            assert!(
                find_command(cmd).is_some(),
                "parser command `{cmd}` has no help entry"
            );
        }
        for c in COMMANDS {
            assert!(
                crate::parse::COMMANDS.contains(&c.name),
                "documented command `{}` is not in the parser's command list",
                c.name
            );
        }
    }

    #[test]
    fn help_documents_every_function() {
        let body = find_topic("expr").unwrap().body;
        for name in crate::plan::Func::NAMES {
            assert!(
                body.split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|w| w == *name),
                "function `{name}` is undocumented in `help expr`"
            );
        }
    }

    #[test]
    fn overview_lists_every_command() {
        let text = overview();
        for c in COMMANDS {
            assert!(text.contains(c.name), "overview omits `{}`", c.name);
        }
    }

    #[test]
    fn render_resolves_commands_aliases_and_topics() {
        assert!(
            render(Some("join"))
                .unwrap()
                .contains("merge one or more CSVs")
        );
        assert!(render(Some("colour")).unwrap().contains("color —")); // alias resolves
        assert!(render(Some("colors")).unwrap().contains("magenta")); // topic
        assert!(render(None).unwrap().contains("commands")); // overview
    }

    #[test]
    fn help_for_a_removed_command_points_at_its_replacement() {
        let msg = render(Some("group")).unwrap_err();
        assert!(msg.contains("agg count by"), "{msg}");
        let msg = render(Some("hdr")).unwrap_err();
        assert!(msg.contains("--header"), "{msg}");
    }

    #[test]
    fn unknown_topic_suggests_and_errors() {
        // `joen` is unambiguously nearest `join`; check the error names the bad
        // topic and offers a suggestion.
        let err = render(Some("joen")).unwrap_err();
        assert!(err.contains("no help for `joen`"), "{err}");
        assert!(err.contains("did you mean `join`"), "{err}");
    }

    #[test]
    fn every_listed_flag_is_one_the_parser_takes() {
        // What the parser makes of a script: its error's message, or the
        // plan.
        let read = |script: &str| match crate::parse::parse(script) {
            Ok(plan) => format!("{plan:?}"),
            Err(e) => e.to_string(),
        };
        for cmd in COMMANDS {
            for flag in cmd.flags {
                for name in flag.names {
                    // The parser reads a flag it does not know just as it
                    // reads a made-up one of the same length, but for the
                    // text. A listed flag must read differently, with or
                    // without a value after it.
                    let unknown = format!("-{}", "Z".repeat(name.len() - 1));
                    let known = ["", " 1"].iter().any(|value| {
                        let with = |flag: &str| read(&format!("{} {flag}{value}", cmd.name));
                        with(name) != with(&unknown).replace(&unknown, name)
                    });
                    assert!(known, "{} {name}", cmd.name);
                }
            }
        }
    }

    #[test]
    fn flags_have_help() {
        for cmd in COMMANDS {
            for flag in cmd.flags {
                assert!(
                    !flag.names.is_empty() && !flag.help.is_empty(),
                    "{}",
                    cmd.name
                );
                assert!(
                    flag.names.iter().all(|n| n.starts_with('-')),
                    "{}",
                    cmd.name
                );
            }
        }
    }
}
