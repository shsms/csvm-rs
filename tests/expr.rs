//! End-to-end tests for the unified expression grammar: the math function set
//! (`sqrt`/`pow`/`exp`/`log`/…), value-level comparison operands (arithmetic,
//! functions, and boolean subexpressions inside `select`/ternary tests), and
//! stateful (`prev()`/`rownum()`) expressions in `select`.

use csvm::exec::{self, RunOpts};
use std::io::BufReader;

mod common;
use common::temp_csv;

fn run(script: &str, input: &str, threads: usize) -> Result<String, String> {
    let mut plan = csvm::parse::parse(script).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(input.as_bytes());
    let header = exec::read_header(&mut reader).map_err(|e| e.to_string())?;
    let out_header = plan.resolve(&header).map_err(|e| e.to_string())?;
    let opts = RunOpts {
        chunk_size: 64, // small, to exercise multi-chunk handling
        threads,
        temp_dir: std::env::temp_dir(),
        sort_buffer: 8 << 20,
        shard_bytes: csvm::exec::DEFAULT_SHARD_BYTES,
    };
    let mut out = Vec::new();
    exec::run(&plan, &out_header, &opts, &mut reader, &mut out).map_err(|e| e.to_string())?;
    String::from_utf8(out).map_err(|e| e.to_string())
}

/// Run single- and multi-threaded; assert identical and return the output.
fn run_checked(script: &str, input: &str) -> String {
    let serial = run(script, input, 1).expect("serial run failed");
    let parallel = run(script, input, 4).expect("parallel run failed");
    assert_eq!(
        serial, parallel,
        "thread count changed output for: {script}"
    );
    serial
}

fn run_file_str(script: &str, path: &std::path::Path, threads: usize) -> String {
    let mut plan = csvm::parse::parse(script).unwrap();
    let (header, data_start, file_len) = exec::read_header_from_path(path).unwrap();
    let out_header = plan.resolve(&header).unwrap();
    let opts = RunOpts {
        chunk_size: 1 << 20,
        threads,
        temp_dir: std::env::temp_dir(),
        sort_buffer: 8 << 20,
        shard_bytes: csvm::exec::DEFAULT_SHARD_BYTES,
    };
    let mut out = Vec::new();
    exec::run_file(
        &plan,
        &out_header,
        &opts,
        exec::InputFile {
            path,
            data_start,
            len: file_len,
        },
        &Default::default(),
        &mut out,
    )
    .unwrap();
    String::from_utf8(out).unwrap()
}

const NUM: &str = "\
price,qty
10,3
20,2
5,4
";

// --- math functions ---------------------------------------------------------

#[test]
fn sqrt_of_a_column() {
    assert_eq!(
        run_checked("add r = sqrt(price * qty) | cols r", NUM),
        "r\n5.47722557505166\n6.32455532033676\n4.47213595499958\n"
    );
}

#[test]
fn pow_is_binary() {
    assert_eq!(
        run_checked("add p = pow(qty, 2) | cols p", NUM),
        "p\n9\n4\n16\n"
    );
}

#[test]
fn pow_wrong_arity_is_a_compile_error() {
    // Specifically an arity error, not "unknown function".
    let e = csvm::parse::parse("add p = pow(qty)")
        .unwrap_err()
        .to_string();
    assert!(e.contains("argument"), "unexpected error: {e}");
    let e = csvm::parse::parse("add p = sqrt(qty, 2)")
        .unwrap_err()
        .to_string();
    assert!(e.contains("argument"), "unexpected error: {e}");
}

#[test]
fn exp_and_log_family() {
    let input = "x\n1\n8\n100\n";
    assert_eq!(
        run_checked("add l = log(exp(x)) | cols l", input),
        "l\n1\n8\n100\n"
    );
    assert_eq!(
        run_checked("add l2 = log2(x) | add l10 = log10(x) | cols l2,l10", input),
        "l2,l10\n0,0\n3,0.903089986991944\n6.64385618977472,2\n"
    );
}

#[test]
fn sign_of_a_column() {
    let input = "x\n5\n-3.2\n0\n";
    assert_eq!(
        run_checked("add s = sign(x) | cols s", input),
        "s\n1\n-1\n0\n"
    );
}

#[test]
fn sqrt_of_negative_is_nan_not_an_abort() {
    // Domain edges follow IEEE (like stats' non-finite policy), so a negative
    // doesn't kill the run; NaN renders via the non-finite fallback.
    assert_eq!(
        run_checked("add r = sqrt(x) | cols r", "x\n-1\n4\n"),
        "r\nNaN\n2\n"
    );
}

// --- value-level comparison operands ----------------------------------------

#[test]
fn bool_value_as_select_comparison_operand() {
    // A parenthesized bool composes into a larger value operand in select,
    // same as the add-side `(a > 0) ++ '!'`.
    let input = "a\n1\n-2\n";
    assert_eq!(
        run_checked("select (a > 0) ++ 'x' == 'tx'", input),
        "a\n1\n"
    );
}

#[test]
fn deeply_nested_expressions_parse_in_linear_time() {
    // Each token position parses once; nesting depth must not multiply work.
    let t = std::time::Instant::now();
    let deep = format!("select {}a + b{} > 0", "(".repeat(24), ")".repeat(24));
    csvm::parse::parse(&deep).unwrap();
    let calls = format!("add x = {}a{}", "abs(".repeat(24), ")".repeat(24));
    csvm::parse::parse(&calls).unwrap();
    assert!(
        t.elapsed() < std::time::Duration::from_secs(1),
        "parser is not linear in nesting depth: {:?}",
        t.elapsed()
    );
}

#[test]
fn malformed_group_reports_the_offending_token() {
    // The error must point at the actual problem (the dangling ')'), not at a
    // healthy token earlier in the group.
    let e = csvm::parse::parse("select (a > 0 &&)")
        .unwrap_err()
        .to_string();
    assert!(e.contains("found ')'"), "wrong error position: {e}");
}

#[test]
fn select_with_arithmetic_comparison() {
    assert_eq!(
        run_checked("select price * qty >= 30", NUM),
        "price,qty\n10,3\n20,2\n"
    );
}

#[test]
fn select_with_function_call() {
    let input = "x\n0.5\n-3\n2\n";
    assert_eq!(run_checked("select abs(x) > 1", input), "x\n-3\n2\n");
}

#[test]
fn bool_equality_in_a_ternary_test() {
    // The motivating case: same-sign detection via boolean equality.
    let input = "grid_active,grid_reactive\n5,3\n-2,4\n-1,-1\n";
    assert_eq!(
        run_checked(
            "add side = ((grid_active >= 0.0) == (grid_reactive >= 0.0)) ? 'leading' : 'lagging' \
             | cols side",
            input
        ),
        "side\nleading\nlagging\nleading\n"
    );
}

#[test]
fn parenthesized_bool_as_a_value() {
    // Bare parens at expression end already worked; a bool value followed by
    // more expression (concat) needs the paren-bool-as-value grammar fix.
    assert_eq!(
        run_checked("add ok = (price > 8) | cols ok", NUM),
        "ok\nt\nt\nf\n"
    );
    assert_eq!(
        run_checked("add s = (price > 8) ++ '!' | cols s", NUM),
        "s\nt!\nt!\nf!\n"
    );
}

#[test]
fn add_bool_of_computed_comparison() {
    assert_eq!(
        run_checked("add big = price * qty > 25 | cols big", NUM),
        "big\nt\nt\nf\n"
    );
}

#[test]
fn concat_comparison_is_lexical() {
    let input = "first,last\nAda,Lovelace\nAlan,Turing\n";
    assert_eq!(
        run_checked("select first ++ last == 'AdaLovelace'", input),
        "first,last\nAda,Lovelace\n"
    );
}

#[test]
fn arithmetic_beats_auto_mode_against_a_bare_column() {
    // `x * 1` is statically numeric, so the untyped column on the right is
    // coerced numerically ("9" < "10" numerically, not lexically).
    let input = "a,b\n9,10\n";
    assert_eq!(run_checked("select a * 1 < b", input), "a,b\n9,10\n");
}

#[test]
fn coalesce_result_type_follows_the_data() {
    // coalesce passes its arguments through, so its static type is unknown: a
    // comparison against the added column must auto-detect per row (numeric
    // when both cells parse, else lexical) instead of assuming numeric, which
    // aborted on text data.
    let input = "a,b,thresh\nbanana,,apple\n,10,20\n";
    assert_eq!(
        run_checked("add c = coalesce(a, b) | select c > thresh | cols c", input),
        "c\nbanana\n"
    );
}

#[test]
fn select_arithmetic_on_non_numeric_aborts() {
    // Specifically the runtime coercion error, not a parse failure.
    let e = run("select x * 2 > 1", "x\nhello\n", 1).unwrap_err();
    assert!(
        e.contains("non-numeric value 'hello'"),
        "unexpected error: {e}"
    );
}

// --- add column = typing ------------------------------------------------------

#[test]
fn add_ternary_column_types_later_comparisons_numeric() {
    // Agreeing numeric ?: branches type the new column, so a later equality
    // against it compares numerically (01 == 1), not lexically.
    let input = "x,y\n5,01\n-1,02\n";
    assert_eq!(
        run_checked(
            "add flag = x > 0 ? 1 : 0 | select flag == y | cols x",
            input
        ),
        "x\n5\n"
    );
}

#[test]
fn add_column_copy_inherits_explicit_type_overrides() {
    // A num()-typed column is a type signal that survives `add z = a`: the copy
    // is strictly numeric, so text on the other side aborts.
    let e = run(
        "add a = num(a) | add z = a | select z > name",
        "a,name\n1,apple\n",
        1,
    )
    .unwrap_err();
    assert!(
        e.contains("non-numeric value 'apple'"),
        "unexpected error: {e}"
    );
    // And str() pins the copy lexical instead of per-row auto-detect.
    let input = "id,other\n9,100\n20,3\n";
    assert_eq!(
        run_checked(
            "add id = str(id) | add id2 = id | select id2 > other | cols id",
            input
        ),
        "id\n9\n"
    );
}

// --- auto-mode compound operands --------------------------------------------

#[test]
fn auto_mode_compound_hard_error_aborts() {
    // Auto mode's leaf coercion is soft (falls back to lexical), but a hard
    // error inside a compound operand still aborts the run.
    let input = "x,y,z\n1,0,2\n";
    let e = run("select coalesce(x / y, x) > z", input, 1).unwrap_err();
    assert!(e.contains("division by zero"), "unexpected error: {e}");
    assert!(!e.contains("add"), "a select abort must not blame add: {e}");
}

#[test]
fn auto_mode_compound_soft_fallback_is_lexical() {
    // Both sides compound and non-numeric: the comparison quietly drops to
    // lexical for the row instead of aborting.
    let input = "a,b,c,d\nbanana,,apple,\n";
    assert_eq!(
        run_checked("select coalesce(a, b) > coalesce(c, d)", input),
        "a,b,c,d\nbanana,,apple,\n"
    );
}

// --- stateful select --------------------------------------------------------

#[test]
fn select_comparison_reading_prev_still_aborts_on_a_bad_first_cell() {
    let err = run("select val - prev(val) >= 0", "val\nx\n", 1).unwrap_err();
    assert!(err.to_string().contains("non-numeric"), "{err}");
}

#[test]
fn select_numeric_comparison_reads_the_row_above_through_prev() {
    let input = "val\n1\n2\n3\n";
    assert_eq!(
        run_checked("select round(prev(val)) < val", input),
        "val\n2\n3\n"
    );
}

#[test]
fn select_auto_comparison_reads_a_text_prev_cell_as_text() {
    // `b` is not a number, so `5 > b` compares the two as text.
    assert_eq!(
        run_checked("select val > prev(val)", "val\nb\n5\n"),
        "val\n"
    );
}

#[test]
fn select_prev_keeps_rows_where_value_changed() {
    let input = "val\n1\n1\n2\n2\n2\n3\n";
    // Row 1 has no row above it, so a comparison that reads prev() is false.
    assert_eq!(run_checked("select val != prev(val)", input), "val\n2\n3\n");
}

#[test]
fn select_comparison_reading_prev_is_false_on_the_first_row() {
    let input = "val\n1\n1\n2\n";
    assert_eq!(run_checked("select val == prev(val)", input), "val\n1\n");
    assert_eq!(run_checked("select val >= prev(val)", input), "val\n1\n2\n");
    // The rest of the condition is still read there.
    assert_eq!(
        run_checked("select rownum() == 1 || val != prev(val)", input),
        "val\n1\n2\n"
    );
    assert_eq!(
        run_checked("select !(val != prev(val))", input),
        "val\n1\n1\n"
    );
    // prev() on the left, and inside an operand's value.
    for cond in [
        "prev(val) == val",
        "abs(val - prev(val)) < 1",
        "prev(val) - val == 0",
        "-prev(val) == -val",
        "val ++ prev(val) == val ++ val",
        "(val > 0 ? prev(val) : 0) == val",
        "(val < 0 ? 0 : prev(val)) == val",
    ] {
        let script = format!("select {cond}");
        assert_eq!(run_checked(&script, input), "val\n1\n", "{cond}");
    }
    // A comparison of a boolean that reads prev() is a plain one: the two
    // spellings of "not changed" agree.
    assert_eq!(
        run_checked("select (val != prev(val)) == 'f'", input),
        "val\n1\n1\n"
    );
    // So is one of a ternary that reads prev() in its test only.
    assert_eq!(
        run_checked("select (val != prev(val) ? 1 : 0) == 0", input),
        "val\n1\n1\n"
    );
    // The first row is the first to reach the statement, not the input's.
    assert_eq!(
        run_checked("select val > 1 | select val == prev(val)", "val\n1\n2\n2\n"),
        "val\n2\n"
    );
}

#[test]
fn select_rownum_samples_rows() {
    let input = "x\na\nb\nc\nd\ne\n";
    assert_eq!(
        run_checked("select rownum() % 2 == 1", input),
        "x\na\nc\ne\n"
    );
}

#[test]
fn stateful_select_is_thread_independent_over_a_file() {
    let mut content = String::from("id,val\n");
    for i in 0..3000u32 {
        content.push_str(&format!("{i},{}\n", (i * 7) % 5));
    }
    let path = temp_csv(&content);
    let serial = run("select val != prev(val)", &content, 1).unwrap();
    for n in [1usize, 2, 4, 8, 16] {
        assert_eq!(
            run_file_str("select val != prev(val)", &path, n),
            serial,
            "threads={n}"
        );
    }
}

// --- select context (-A/-B) --------------------------------------------------

const ONE_TO_EIGHT: &str = "v\n1\n2\n3\n4\n5\n6\n7\n8\n";

#[test]
fn select_before_shows_the_row_above_each_match() {
    // The row above a match is the row entering the select, so it carries
    // its own d.
    let input = "v\n1\n2\n30\n31\n4\n50\n";
    let want = "v,d\n2,1\n30,28\n4,-27\n50,46\n";
    assert_eq!(
        run_checked("add d = v - prev(v) | select -B 1 d > 10", input),
        want
    );
    assert_eq!(
        run_checked("add d = v - prev(v) | select -B1 d > 10", input),
        want
    );
}

#[test]
fn select_after_shows_the_rows_below_each_match() {
    assert_eq!(
        run_checked("select -A 2 v == 3", ONE_TO_EIGHT),
        "v\n3\n4\n5\n"
    );
    assert_eq!(
        run_checked("select -A2 v == 3", ONE_TO_EIGHT),
        "v\n3\n4\n5\n"
    );
    // Past the last row there is nothing more to show.
    assert_eq!(run_checked("select -A 5 v == 7", ONE_TO_EIGHT), "v\n7\n8\n");
}

#[test]
fn select_context_windows_merge_without_repeating_a_row() {
    assert_eq!(
        run_checked("select -B 2 -A 1 v % 3 == 0", ONE_TO_EIGHT),
        "v\n1\n2\n3\n4\n5\n6\n7\n"
    );
    // A match inside another's -A window restarts the count.
    assert_eq!(
        run_checked("select -A 1 v >= 2 && v <= 3", ONE_TO_EIGHT),
        "v\n2\n3\n4\n"
    );
}

#[test]
fn select_before_a_match_on_the_first_row_shows_nothing_above() {
    assert_eq!(run_checked("select -B 3 v == 1", ONE_TO_EIGHT), "v\n1\n");
}

#[test]
fn select_context_of_zero_is_a_plain_select() {
    assert_eq!(
        run_checked("select -B 0 -A 0 v == 4", ONE_TO_EIGHT),
        "v\n4\n"
    );
    // A plain select is a statement, which can run sharded.
    let plan = csvm::parse::parse("select -B 0 -A 0 v == 4").unwrap();
    assert!(
        matches!(plan.stages.as_slice(), [csvm::plan::Stage::Transform(_)]),
        "{:?}",
        plan.stages
    );
}

#[test]
fn select_negated_columns_named_like_its_flags_stay_expressions() {
    // A bare -A or -B is a flag only when a count follows it.
    let input = "A,Ax,v\n-1,-1,1\n1,1,2\n";
    assert_eq!(run_checked("select -A > 0", input), "A,Ax,v\n-1,-1,1\n");
    assert_eq!(run_checked("select -Ax > 0", input), "A,Ax,v\n-1,-1,1\n");
    // A second -v starts the expression too: `-v > -2` holds on the first
    // row only.
    assert_eq!(run_checked("select -v -v > -2", input), "A,Ax,v\n1,1,2\n");
}

#[test]
fn select_context_with_v_surrounds_the_rows_that_do_not_match() {
    for script in [
        "select -v -B 1 v != 3",
        "select -B 1 -v v != 3",
        "select -B1 -v v != 3",
    ] {
        assert_eq!(
            run_checked(script, "v\n1\n2\n3\n4\n5\n"),
            "v\n2\n3\n",
            "{script}"
        );
    }
}

#[test]
fn select_context_prev_reads_every_row_entering_the_select() {
    // Rows 2 and 3 are not shown, but the 2 still compares against them.
    assert_eq!(
        run_checked("select -B 1 v != prev(v)", "v\n1\n1\n1\n2\n"),
        "v\n1\n2\n"
    );
}

#[test]
fn select_context_then_head_stops_after_n_rows() {
    let input = "v\n1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
    assert_eq!(
        run_checked("select -A 1 v % 2 == 0 | head 3", input),
        "v\n2\n3\n4\n"
    );
    // The bad cell after them would abort the run if it were read.
    assert_eq!(
        run_checked("select -A 1 v >= 2 | head 2", "v\n1\n2\n3\nx\n"),
        "v\n2\n3\n"
    );
}

#[test]
fn select_context_after_a_sort_reads_the_sorted_order() {
    assert_eq!(
        run_checked("sort v=nr | select -B 1 v == 3", "v\n3\n1\n5\n2\n4\n"),
        "v\n4\n3\n"
    );
}

#[test]
fn select_context_after_a_blocking_stage_runs_in_memory() {
    // A `tail` first makes the whole plan run over materialized rows.
    assert_eq!(
        run_checked("tail 6 | select -B 1 -A 1 v == 5", ONE_TO_EIGHT),
        "v\n4\n5\n6\n"
    );
}

#[test]
fn select_context_is_thread_independent_over_a_file() {
    let mut content = String::from("id,val\n");
    for i in 0..3000u32 {
        content.push_str(&format!("{i},{}\n", (i * 7) % 11));
    }
    let path = temp_csv(&content);
    let script = "add d = val - prev(val) | select -B 2 -A 1 d > 5";
    let serial = run(script, &content, 1).unwrap();
    assert!(serial.lines().count() > 100, "too few rows to mean much");
    for n in [1usize, 2, 4, 8, 16] {
        assert_eq!(run_file_str(script, &path, n), serial, "threads={n}");
    }
}

#[test]
fn select_context_errors_name_the_flag() {
    for (script, want) in [
        ("select -B 1 -B 2 v > 1", "select takes -B only once"),
        ("select -A1 -A 1 v > 1", "select takes -A only once"),
        (
            "select -B 99999999999999999999999 v > 1",
            "select -B expects a row count, got '99999999999999999999999'",
        ),
        ("select -B 1", "select expects an expression"),
    ] {
        let err = run(script, ONE_TO_EIGHT, 1).unwrap_err();
        assert!(err.contains(want), "{script}: {err}");
    }
}

#[test]
fn num_casts_and_normalises() {
    // num() reads the cell as a number, so the output is the normalised
    // number (007 -> 7, 1e3 -> 1000, blank -> 0) and a non-number aborts.
    let input = "id,qty\n1,007\n2,1e3\n3,\n";
    assert_eq!(
        run_checked("add qty = num(qty)", input),
        "id,qty\n1,7\n2,1000\n3,0\n"
    );
    let err = run("add qty = num(qty)", "id,qty\n1,x\n", 1).unwrap_err();
    assert!(err.contains("non-numeric value 'x'"), "{err}");
    assert!(run("add q = num(qty, qty)", input, 1).is_err()); // unary
}

#[test]
fn num_makes_an_equality_numeric() {
    // == between two untyped columns is lexical; num() on either side makes
    // the whole comparison numeric.
    let input = "a,b\n1000,1e3\n10,9\n";
    assert_eq!(run_checked("select a == b", input), "a,b\n");
    assert_eq!(run_checked("select num(a) == b", input), "a,b\n1000,1e3\n");
}

#[test]
fn num_and_str_type_the_column_they_replace() {
    // `add n = num(n)` types the column numeric, so a bare sort on it is
    // numeric; `add n = str(n)` pins it lexical.
    let input = "n\n10\n9\n100\n";
    assert_eq!(
        run_checked("add n = num(n) | sort n", input),
        "n\n9\n10\n100\n"
    );
    assert_eq!(
        run_checked("add n = str(n) | sort n", input),
        "n\n10\n100\n9\n"
    );
}

#[test]
fn str_keeps_text_and_formats_numbers() {
    let input = "n\n2.50\n";
    assert_eq!(
        run_checked("add s = str(n) | add t = str(n * 2)", input),
        "n,s,t\n2.50,2.50,5\n"
    );
    assert_eq!(run_checked("add k = str(3.50)", input), "n,k\n2.50,3.5\n");
}

#[test]
fn epoch_reads_timestamps_and_rejects_other_text() {
    let input = "t\n2026-10-20 00:01:00+00:00\n2026-10-20T02:01:30+02:00\n1970-01-02\n";
    // A column, prev(), a literal and a compound argument.
    let script = "add s = epoch(t) | add d = epoch(t) - epoch(prev(t)) \
                  | add k = epoch('1970-01-02') | add c = epoch(trim(t)) == s | cols s,d,k,c";
    assert_eq!(
        run_checked(script, input),
        "s,d,k,c\n1792454460,0,86400,t\n1792454490,30,86400,t\n86400,-1792368090,86400,t\n"
    );
    // Typed numeric: text would sort "1792454400" first.
    assert_eq!(
        run_checked(
            "add s = epoch(t) | sort s | cols s",
            "t\n2026-10-20\n1970-01-02\n"
        ),
        "s\n86400\n1792454400\n"
    );
    for cell in ["soon", "", "2026-02-31"] {
        let e = run("add s = epoch(t)", &format!("t,x\n{cell},1\n"), 1).unwrap_err();
        assert!(
            e.contains(&format!("epoch() got '{cell}', not a date or time")),
            "{e}"
        );
    }
}
