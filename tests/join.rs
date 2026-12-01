//! End-to-end tests for `join`: the four join types, composite/aliased keys,
//! one-to-many fan-out, column-clash suffixing (default and configured), a
//! right-side sub-pipeline, post-join stages, and the error paths. The left
//! side is fed as a stream; the right side is a temp file (its build side).

use csvm::exec::{self, RunOpts};
use std::io::BufReader;

mod common;
use common::temp_csv;

/// Run `script` over `left` (a streamed input), driving the same steps as the
/// binary: parse, prepare joins (reads right files), resolve, run.
fn run(script: &str, left: &str) -> Result<String, String> {
    let mut plan = csvm::parse::parse(script).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(left.as_bytes());
    let header = exec::read_header(&mut reader).map_err(|e| e.to_string())?;
    exec::prepare_joins(&mut plan).map_err(|e| e.to_string())?;
    let out_header = plan.resolve(&header).map_err(|e| e.to_string())?;
    let opts = RunOpts {
        chunk_size: 64, // small, to exercise multi-chunk reads on the left
        threads: 1,
        temp_dir: std::env::temp_dir(),
        sort_buffer: 1 << 20,
        shard_bytes: csvm::exec::DEFAULT_SHARD_BYTES,
    };
    let mut out = Vec::new();
    exec::run(&plan, &out_header, &opts, &mut reader, &mut out).map_err(|e| e.to_string())?;
    String::from_utf8(out).map_err(|e| e.to_string())
}

const SALES: &str = "id,sku,qty\n1,A,3\n2,B,1\n3,A,5\n4,C,2\n";
const PRICES: &str = "sku,price,qty\nA,10,100\nB,20,200\nD,40,400\n";

#[test]
fn inner_join_keeps_matches_and_suffixes_clash() {
    let p = temp_csv(PRICES);
    // `qty` is on both sides (non-key) → right one becomes `qty_r`.
    let out = run(&format!("join {} on sku", p.display()), SALES).unwrap();
    assert_eq!(
        out,
        "id,sku,qty,price,qty_r\n\
         1,A,3,10,100\n\
         2,B,1,20,200\n\
         3,A,5,10,100\n"
    );
}

#[test]
fn a_clash_whose_suffixed_names_are_taken_gets_a_number() {
    let right = temp_csv("id,x\n1,R\n");
    let out = run(
        &format!("join {} on id", right.display()),
        "id,x,x_r,x_r_r\n1,a,b,c\n",
    )
    .unwrap();
    assert_eq!(out, "id,x,x_r,x_r_r,x_r_r2\n1,a,b,c,R\n");
}

#[test]
fn left_join_pads_unmatched_right() {
    let p = temp_csv(PRICES);
    let out = run(&format!("join -l {} on sku", p.display()), SALES).unwrap();
    assert_eq!(
        out,
        "id,sku,qty,price,qty_r\n\
         1,A,3,10,100\n\
         2,B,1,20,200\n\
         3,A,5,10,100\n\
         4,C,2,,\n"
    );
}

#[test]
fn right_join_appends_unmatched_right_with_key_coalesced() {
    let p = temp_csv(PRICES);
    let out = run(&format!("join -r {} on sku", p.display()), SALES).unwrap();
    // Unmatched right row D: left cols empty except the key `sku`.
    assert_eq!(
        out,
        "id,sku,qty,price,qty_r\n\
         1,A,3,10,100\n\
         2,B,1,20,200\n\
         3,A,5,10,100\n\
         ,D,,40,400\n"
    );
}

#[test]
fn full_join_is_left_then_unmatched_right() {
    let p = temp_csv(PRICES);
    let out = run(&format!("join -F {} on sku", p.display()), SALES).unwrap();
    assert_eq!(
        out,
        "id,sku,qty,price,qty_r\n\
         1,A,3,10,100\n\
         2,B,1,20,200\n\
         3,A,5,10,100\n\
         4,C,2,,\n\
         ,D,,40,400\n"
    );
}

#[test]
fn one_to_many_fans_out() {
    let right = temp_csv("sku,tag\nA,x\nA,y\nB,z\n");
    let out = run(&format!("join {} on sku", right.display()), SALES).unwrap();
    // The two A rows each match both A tags → fan-out.
    assert_eq!(
        out,
        "id,sku,qty,tag\n\
         1,A,3,x\n\
         1,A,3,y\n\
         2,B,1,z\n\
         3,A,5,x\n\
         3,A,5,y\n"
    );
}

#[test]
fn aliased_key_names() {
    let right = temp_csv("item,price\nA,10\nB,20\n");
    let out = run(&format!("join {} on sku=item", right.display()), SALES).unwrap();
    assert_eq!(out, "id,sku,qty,price\n1,A,3,10\n2,B,1,20\n3,A,5,10\n");
}

#[test]
fn composite_key() {
    // Both `sku` and `qty` are keys, so the right `qty` is a key (dropped).
    let right = temp_csv("sku,qty,loc\nA,3,NY\nA,5,LA\n");
    let out = run(&format!("join {} on sku,qty", right.display()), SALES).unwrap();
    assert_eq!(out, "id,sku,qty,loc\n1,A,3,NY\n3,A,5,LA\n");
}

#[test]
fn right_sub_pipeline_filters_and_projects() {
    let p = temp_csv(PRICES);
    // The `|` lives inside the parens; only price>15 (B) survives the right side.
    let out = run(
        &format!(
            "join (cols sku,price | select price > 15) {} on sku",
            p.display()
        ),
        SALES,
    )
    .unwrap();
    assert_eq!(out, "id,sku,qty,price\n2,B,1,20\n");
}

#[test]
fn stages_compose_after_join() {
    let p = temp_csv(PRICES);
    let out = run(
        &format!(
            "join {} on sku | sort price=nr | cols id,price",
            p.display()
        ),
        SALES,
    )
    .unwrap();
    assert_eq!(out, "id,price\n2,20\n1,10\n3,10\n");
}

#[test]
fn configured_suffixes_apply_to_both_sides() {
    let p = temp_csv(PRICES);
    let out = run(&format!("join -L _s -R _p {} on sku", p.display()), SALES).unwrap();
    // Only the clashing `qty` is suffixed; `price` (no clash) is untouched.
    assert_eq!(
        out,
        "id,sku,qty_s,price,qty_p\n\
         1,A,3,10,100\n\
         2,B,1,20,200\n\
         3,A,5,10,100\n"
    );
}

#[test]
fn missing_key_column_errors() {
    let p = temp_csv(PRICES);
    let err = run(&format!("join {} on nope", p.display()), SALES).unwrap_err();
    assert!(err.contains("nope"), "got: {err}");
}

#[test]
fn stdin_right_side_rejected() {
    let err = csvm::parse::parse("join - on sku").unwrap_err().to_string();
    assert!(err.contains("not stdin"), "got: {err}");
}

#[test]
fn multi_file_join_shared_trailing_keys() {
    // The long-format widening this form was built for: each right file has
    // its own sub-pipeline, one trailing `on` shared by all.
    let pv = temp_csv("timestamp,metric,value\n1,pv,5\n2,pv,6\n");
    let batt = temp_csv("timestamp,metric,value\n1,batt,7\n2,batt,8\n");
    let out = run(
        &format!(
            "join (rename value=pv | cols -v metric) {}, \
             (rename value=batt | cols -v metric) {} on timestamp",
            pv.display(),
            batt.display()
        ),
        "timestamp,grid\n1,10\n2,20\n",
    )
    .unwrap();
    assert_eq!(
        out,
        "timestamp,grid,pv,batt\n\
         1,10,5,7\n\
         2,20,6,8\n"
    );
}

#[test]
fn multi_file_join_per_item_keys() {
    let prices = temp_csv("sku,price\nA,10\nB,20\n");
    let tags = temp_csv("oid,tag\n1,x\n2,y\n");
    let out = run(
        &format!(
            "join {} on sku, {} on id=oid",
            prices.display(),
            tags.display()
        ),
        "id,sku\n1,A\n2,B\n",
    )
    .unwrap();
    assert_eq!(
        out,
        "id,sku,price,tag\n\
         1,A,10,x\n\
         2,B,20,y\n"
    );
}

#[test]
fn forgotten_per_file_on_gets_a_hint() {
    // `join a.csv on x, b.csv` reads `b.csv` as another key column (it is
    // lexically identical to a composite key list), so it fails at resolve —
    // with a hint that it was read as an extra join key.
    let prices = temp_csv("sku,price\nA,10\n");
    let tags = temp_csv("oid,tag\n1,x\n");
    let err = run(
        &format!("join {} on sku, {}", prices.display(), tags.display()),
        SALES,
    )
    .unwrap_err();
    assert!(err.contains("did you forget its `on`"), "got: {err}");
}

#[test]
fn shared_form_hint_is_provenance_based() {
    let a = temp_csv("sku,x\nA,1\n");
    let b = temp_csv("sku,y\nA,2\n");
    // A dot-free continuation key hints too (it may be a forgotten file);
    // the keyless first item inherits the same provenance boundary.
    let err = run(
        &format!("join {}, {} on sku, nope", a.display(), b.display()),
        SALES,
    )
    .unwrap_err();
    assert!(err.contains("did you forget its `on`"), "got: {err}");
    // ...while a misspelled key from the `on` clause itself does not.
    let err = run(
        &format!("join {}, {} on skux", a.display(), b.display()),
        SALES,
    )
    .unwrap_err();
    assert!(!err.contains("did you forget"), "got: {err}");
}

#[test]
fn explicit_dotted_key_gets_no_hint() {
    // A missing key from an item's own `on` clause is a plain column error,
    // even when its name looks like a file (`user.id` is a normal header).
    let p = temp_csv("sku,price\nA,10\n");
    let err = run(&format!("join {} on user.id", p.display()), SALES).unwrap_err();
    assert!(err.contains("column not found"), "got: {err}");
    assert!(!err.contains("did you forget"), "got: {err}");
}

#[test]
fn join_keeps_the_left_columns_types() {
    // A str()-typed column on the left side still pins a sort after the join;
    // the right side's columns arrive untyped.
    let right = temp_csv("id,tag\n1,a\n2,b\n3,c\n");
    let out = run(
        &format!(
            "add qty = str(qty) | join {} on id | sort qty",
            right.display()
        ),
        "id,qty\n1,10\n2,9\n3,100\n",
    )
    .unwrap();
    assert_eq!(out, "id,qty,tag\n1,10,a\n3,100,c\n2,9,b\n");
}

#[test]
fn a_join_pattern_joins_each_file_with_its_part() {
    let dir = common::TempDir::new();
    dir.write("pv.1.csv", "ts,v\n1,10\n2,20\n");
    dir.write("pv.2.csv", "ts,v\n1,11\n2,21\n");
    let script = format!("join {} on ts", dir.at("pv.{1,2}.csv"));
    assert_eq!(
        run(&script, "ts,load\n1,5\n2,6\n").unwrap(),
        "ts,load,v_1,v_2\n1,5,10,11\n2,6,20,21\n"
    );
}

#[test]
fn a_join_star_takes_files_in_natural_order() {
    let dir = common::TempDir::new();
    dir.write("pv.10.csv", "ts,v\n1,100\n");
    dir.write("pv.9.csv", "ts,v\n1,9\n");
    let script = format!("join {} on ts", dir.at("pv.*.csv"));
    assert_eq!(run(&script, "ts\n1\n").unwrap(), "ts,v_9,v_10\n1,9,100\n");
}

#[test]
fn a_join_pattern_runs_its_sub_pipeline_on_each_file() {
    let dir = common::TempDir::new();
    dir.write("a.x.csv", "ts,v\n1,1\n2,4\n");
    dir.write("a.y.csv", "ts,v\n1,2\n2,8\n");
    let script = format!("join (add d = v - prev(v)) {} on ts", dir.at("a.{x,y}.csv"));
    assert_eq!(
        run(&script, "ts\n1\n2\n").unwrap(),
        "ts,v_x,d_x,v_y,d_y\n1,1,0,2,0\n2,4,3,8,6\n"
    );
}

#[test]
fn a_join_pattern_error_is_reported() {
    let dir = common::TempDir::new();
    dir.write("pv.1.csv", "ts,v\n1,10\n");
    let e = run(&format!("join {} on ts", dir.at("pv.{1,2}.csv")), "ts\n1\n").unwrap_err();
    assert!(e.contains("no such file") && e.contains("pv.2.csv"), "{e}");
    let e = run(&format!("join {} on ts", dir.at("q.*.csv")), "ts\n1\n").unwrap_err();
    assert!(e.contains("no file matches"), "{e}");
}

#[test]
fn per_item_suffixes_apply_to_their_own_file() {
    let dir = common::TempDir::new();
    let b = dir.write("b.csv", "k,v\n1,2\n");
    let c = dir.write("c.csv", "k,v\n1,3\n");
    let script = format!("join -R _b {b} on k, -R _c {c} on k");
    assert_eq!(
        run(&script, "k,v\n1,1\n").unwrap(),
        "k,v,v_b,v_c\n1,1,2,3\n"
    );
}

/// Run a script that names its input with `from`.
fn run_from(script: &str) -> Result<String, String> {
    let mut plan = csvm::parse::parse(script).map_err(|e| e.to_string())?;
    let input = exec::prepare_from(&mut plan, None, &mut csvm::pattern::RealFs)
        .map_err(|e| e.to_string())?
        .expect("the script has a from")
        .path;
    exec::prepare_joins(&mut plan).map_err(|e| e.to_string())?;
    let path = std::path::Path::new(&input);
    let (header, data_start, len) = exec::read_header_from_path(path).map_err(|e| e.to_string())?;
    let out_header = plan.resolve(&header).map_err(|e| e.to_string())?;
    let opts = RunOpts {
        chunk_size: 64,
        threads: 1,
        temp_dir: std::env::temp_dir(),
        sort_buffer: 8 << 20,
        shard_bytes: exec::DEFAULT_SHARD_BYTES,
    };
    let mut out = Vec::new();
    exec::run_file(
        &plan,
        &out_header,
        &opts,
        exec::InputFile {
            path,
            data_start,
            len,
        },
        &Default::default(),
        &mut out,
    )
    .map_err(|e| e.to_string())?;
    Ok(String::from_utf8(out).unwrap())
}

#[test]
fn from_joins_every_file_and_suffixes_the_first_too() {
    let dir = common::TempDir::new();
    dir.write("pv.1.csv", "timestamp,value\n1,nan\n2,10\n3,14\n");
    dir.write("pv.2.csv", "timestamp,value\n1,5\n2,7\n3,nan\n");
    let script = format!(
        "fn prep() {{ select value != \"nan\" | add diff = value - prev(value) }}\n\
         from (prep()) {} on timestamp",
        dir.at("pv.{1..2}.csv")
    );
    assert_eq!(
        run_from(&script).unwrap(),
        "timestamp,value_1,diff_1,value_2,diff_2\n2,10,0,7,2\n"
    );
}

#[test]
fn from_one_file_is_that_file_as_the_input() {
    let dir = common::TempDir::new();
    let a = dir.write("a.csv", "k,v\n1,2\n3,4\n");
    assert_eq!(
        run_from(&format!("from {a} | select v > 2")).unwrap(),
        "k,v\n3,4\n"
    );
    assert_eq!(
        run_from(&format!("from (add w = v * 2) {a}")).unwrap(),
        "k,v,w\n1,2,4\n3,4,8\n"
    );
}

#[test]
fn from_a_pattern_of_one_file_is_still_suffixed() {
    let dir = common::TempDir::new();
    dir.write("only.7.csv", "k,v\n1,2\n");
    assert_eq!(
        run_from(&format!("from {}", dir.at("only.*.csv"))).unwrap(),
        "k_7,v_7\n1,2\n"
    );
    assert_eq!(
        run_from(&format!("from {} on k", dir.at("only.*.csv"))).unwrap(),
        "k,v_7\n1,2\n"
    );
}

#[test]
fn from_several_files_needs_on() {
    let dir = common::TempDir::new();
    dir.write("p.1.csv", "k,v\n1,2\n");
    dir.write("p.2.csv", "k,v\n1,3\n");
    let e = run_from(&format!("from {}", dir.at("p.*.csv"))).unwrap_err();
    assert!(
        e.contains("from joins several files: give `on KEYS`"),
        "{e}"
    );
}

#[test]
fn from_a_file_after_a_shared_on_is_not_dropped() {
    let dir = common::TempDir::new();
    let a = dir.write("a.csv", "k,v\n1,2\n");
    let b = dir.write("b.csv", "k,w\n1,3\n");
    let e = run_from(&format!("from {a} on k, {b}")).unwrap_err();
    assert!(e.contains("did you forget its `on`?"), "{e}");
}

#[test]
fn from_items_without_on_after_one_with_it_are_an_error() {
    let dir = common::TempDir::new();
    let a = dir.write("a.csv", "ts,v\n1,a\n2,b\n");
    let b = dir.write("b.csv", "ts,w\n1,x\n2,y\n");
    for script in [
        format!("from {a} on ts, (cols ts,w) {b}"),
        format!("from {a} on ts, -R _b {b}"),
    ] {
        let e = run_from(&script).unwrap_err();
        assert!(e.contains("give every file its own `on`"), "{script}: {e}");
    }
}
