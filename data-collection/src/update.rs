//! Extend an existing fingerprints.json with blocks after its window.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Parser;
use duckdb::Connection;
use jsonrpc::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::analysis::schema_ref;
use super::lookup::{call, client};
use super::{
    BlockOutcome, CliChainType, DuckDbSink, Progress, RowSink, ScanRange, VerboseTx, analyze_txs,
    decode_verbose,
};

/// Recent tip blocks omitted by default because they are most exposed to reorgs.
const REORG_SAFETY_BLOCKS: i32 = 5;

/// Time one RPC call may take. A verbosity-3 block runs to tens of MB.
const RPC_TIMEOUT: Duration = Duration::from_secs(120);

/// `getblockchaininfo`, the fields the scan needs.
#[derive(Deserialize)]
struct ChainInfo {
    chain: CliChainType,
    /// Tip height.
    blocks: i32,
}

/// `getblock` at verbosity 3: each tx with the outputs its inputs spend.
#[derive(Deserialize)]
struct RpcBlock {
    previousblockhash: Option<String>,
    tx: Vec<VerboseTx>,
}

#[derive(Debug, Parser)]
pub(crate) struct UpdateArgs {
    /// Existing fingerprints.json to extend.
    prev_path: PathBuf,
    /// Where to write the merged fingerprints.json. Overwritten if it exists.
    out_path: PathBuf,
    /// Last height to include. omit to stop at tip - 5.
    #[arg(long)]
    update_end: Option<u32>,
}

/// The fingerprints.json written by `etl/fingerprints.sql`.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Fingerprints {
    window: Window,
    total: u64,
    fingerprints: Vec<Fingerprint>,
    /// `unit`, `note`, and anything else, passed through untouched.
    #[serde(flatten)]
    rest: Map<String, Value>,
}

/// The blocks the counts cover.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Window {
    start_height: u32,
    end_height: u32,
    blocks: u64,
    /// Hash of the block at `end_height`; absent in files written before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end_hash: Option<String>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Fingerprint {
    state: String,
    n: u64,
    id: u64,
    /// The facet fields; only `state` and `n` matter for merging.
    #[serde(flatten)]
    facets: Map<String, Value>,
}

pub(crate) fn update(args: UpdateArgs) -> Result<(), String> {
    let text = std::fs::read_to_string(&args.prev_path)
        .map_err(|e| format!("read {}: {e}", args.prev_path.display()))?;
    let mut old: Fingerprints =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", args.prev_path.display()))?;
    let old_end = old.window.end_height;
    let end_hash = old.window.end_hash.clone();

    let db = with_suffix(&args.out_path, ".scan.duckdb");
    // A killed run leaves the file behind, and `DuckDbSink::create` refuses an existing one.
    remove_scan(&db);
    let result = scan_new_blocks(&args, &db, old_end, end_hash.as_deref()).and_then(|scanned| {
        if scanned {
            fuse(&mut old, &db)
        } else {
            eprintln!("no new blocks after height {old_end}; writing the file unchanged");
            Ok(())
        }
    });
    remove_scan(&db);
    result?;

    let bytes = serde_json::to_vec(&old).map_err(|e| e.to_string())?;
    write_atomic(&args.out_path, &bytes)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut suffixed = path.as_os_str().to_os_string();
    suffixed.push(suffix);
    suffixed.into()
}

/// Write through a unique sibling temp file, then atomically replace `path`.
///
/// Keeps an existing file's permissions. A new file gets the umask default, as with
/// `std::fs::write`, rather than the temp file's owner-only mode.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    let mut tmp = builder
        .tempfile_in(parent)
        .map_err(|e| format!("create temporary file beside {}: {e}", path.display()))?;
    if let Ok(existing) = std::fs::metadata(path) {
        tmp.as_file()
            .set_permissions(existing.permissions())
            .map_err(|e| format!("copy permissions of {}: {e}", path.display()))?;
    }
    tmp.write_all(bytes)
        .map_err(|e| format!("write temporary file for {}: {e}", path.display()))?;
    tmp.as_file()
        .sync_all()
        .map_err(|e| format!("sync temporary file for {}: {e}", path.display()))?;
    tmp.persist(path)
        .map_err(|e| format!("replace {}: {}", path.display(), e.error))?;
    Ok(())
}

fn remove_scan(db: &Path) {
    let _ = std::fs::remove_file(db);
    let _ = std::fs::remove_file(format!("{}.wal", db.display()));
}

/// Scan the blocks after `old_end` into `db`. Returns false if there is nothing to scan.
fn scan_new_blocks(
    args: &UpdateArgs,
    db: &Path,
    old_end: u32,
    end_hash: Option<&str>,
) -> Result<bool, String> {
    let (old_end, start) = next_height(old_end)?;

    let client = client(RPC_TIMEOUT)?;
    let info: ChainInfo = call(&client, "getblockchaininfo", json!([]))?;
    check_tip_contains(info.blocks, old_end)?;
    let old_end_hash: String = call(&client, "getblockhash", json!([old_end]))?;
    check_end_hash(old_end, end_hash, &old_end_hash)?;
    let end = end_height(args.update_end, info.blocks)?;
    if end < start {
        return Ok(false);
    }

    let range = ScanRange {
        chain: info.chain,
        start_height: start,
        end_height: end,
    };
    let mut sink: Box<dyn RowSink> =
        Box::new(DuckDbSink::create(db, &range, &schema_ref().columns)?);
    eprintln!(
        "scanning {} block(s) from height {start} to {end}",
        end - start + 1
    );
    let mut progress = Progress::new((end - start + 1) as u64);
    let mut prev_hash = old_end_hash;
    for height in start..=end {
        let (hash, outcome) = scan_block(&client, height, &prev_hash, sink.as_mut())?;
        sink.end_block(&outcome)?;
        progress.record(height, &outcome);
        prev_hash = hash;
    }
    let rows = sink.finish()?;
    progress.finish();
    eprintln!("wrote {} ({rows} rows)", db.display());
    Ok(true)
}

fn next_height(old_end: u32) -> Result<(i32, i32), String> {
    let old_end =
        i32::try_from(old_end).map_err(|_| format!("end_height {old_end} does not fit in i32"))?;
    let start = old_end
        .checked_add(1)
        .ok_or_else(|| format!("end_height {old_end} cannot be extended"))?;
    Ok((old_end, start))
}

fn check_tip_contains(tip: i32, height: i32) -> Result<(), String> {
    if tip < height {
        return Err(format!("no block at height {height} on this node"));
    }
    Ok(())
}

/// Fetch block `height` and analyze it into `sink`, returning its hash.
///
/// Blocks are fetched by height one call at a time, so each must build on
/// `prev_hash` or the chain changed under the scan.
fn scan_block(
    client: &Client,
    height: i32,
    prev_hash: &str,
    sink: &mut dyn RowSink,
) -> Result<(String, BlockOutcome), String> {
    let hash: String = call(client, "getblockhash", json!([height]))?;
    let block: RpcBlock = call(client, "getblock", json!([hash, 3]))?;
    check_previous_hash(height, &hash, prev_hash, block.previousblockhash.as_deref())?;
    let (txs, prevouts): (Vec<_>, Vec<_>) = block
        .tx
        .iter()
        .map(decode_verbose)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("block {hash}: {e}"))?
        .into_iter()
        .unzip();
    let outcome = analyze_txs(height, hash.clone(), &txs, &prevouts, sink)?;
    Ok((hash, outcome))
}

fn check_previous_hash(
    height: i32,
    hash: &str,
    expected: &str,
    actual: Option<&str>,
) -> Result<(), String> {
    if actual != Some(expected) {
        return Err(format!(
            "block {height} ({hash}) does not build on {expected}; the chain reorganized during the scan, so rerun"
        ));
    }
    Ok(())
}

/// The file's counts include its last block, so it must still be on the node's chain.
fn check_end_hash(old_end: i32, end_hash: Option<&str>, node_hash: &str) -> Result<(), String> {
    let Some(hash) = end_hash else {
        eprintln!(
            "warning: file has no window.end_hash, so a reorg at height {old_end} cannot be detected"
        );
        return Ok(());
    };
    if node_hash != hash {
        return Err(format!(
            "block {old_end} is {node_hash} on this node but {hash} in the file; \
             the chain reorganized past the file's end, so rebuild it with `start`"
        ));
    }
    Ok(())
}

/// Last height to scan: `--update-end`, or [`REORG_SAFETY_BLOCKS`] below the tip.
fn end_height(update_end: Option<u32>, tip: i32) -> Result<i32, String> {
    let Some(end) = update_end else {
        return Ok(tip - REORG_SAFETY_BLOCKS);
    };
    let end = i32::try_from(end).map_err(|_| format!("update_end {end} does not fit in i32"))?;
    if end > tip {
        return Err(format!("update_end {end} is above the chain tip {tip}"));
    }
    Ok(end)
}

/// Run the etl query on the scan in `db`, giving the same JSON as the etl tool.
fn aggregate(db: &Path) -> Result<Fingerprints, String> {
    let conn = Connection::open(db).map_err(|e| format!("open {}: {e}", db.display()))?;
    let text: String = conn
        .query_row(include_str!("../../etl/fingerprints.sql"), [], |r| r.get(0))
        .map_err(|e| format!("aggregate {}: {e}", db.display()))?;
    serde_json::from_str(&text)
        .map_err(|e| format!("aggregate {} returned invalid JSON: {e}", db.display()))
}

fn fuse(old: &mut Fingerprints, db: &Path) -> Result<(), String> {
    let new = aggregate(db)?;

    let mut merged: HashMap<String, Fingerprint> = HashMap::new();
    for fp in old.fingerprints.drain(..).chain(new.fingerprints) {
        match merged.entry(fp.state.clone()) {
            Entry::Occupied(mut e) => {
                let count = e.get().n.checked_add(fp.n).ok_or_else(|| {
                    format!("count for fingerprint {:?} overflowed u64", fp.state)
                })?;
                e.get_mut().n = count;
            }
            Entry::Vacant(e) => {
                e.insert(fp);
            }
        }
    }

    // Same order and ids as the etl query: count descending, then state.
    let mut ranked: Vec<Fingerprint> = merged.into_values().collect();
    ranked.sort_by(|a, b| b.n.cmp(&a.n).then_with(|| a.state.cmp(&b.state)));
    for (id, fp) in ranked.iter_mut().enumerate() {
        fp.id = id as u64;
    }

    old.total = ranked
        .iter()
        .try_fold(0_u64, |total, fingerprint| total.checked_add(fingerprint.n))
        .ok_or_else(|| "merged fingerprint total overflowed u64".to_string())?;
    old.window.end_height = new.window.end_height;
    old.window.end_hash = new.window.end_hash;
    old.window.blocks = old
        .window
        .blocks
        .checked_add(new.window.blocks)
        .ok_or_else(|| "merged block count overflowed u64".to_string())?;
    old.fingerprints = ranked;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RowSink;
    use crate::analysis::normalize::NormalizedTx;
    use crate::tests::{db_path, feed, range};

    fn scan(name: &str, start: i32, end: i32) -> PathBuf {
        let path = db_path(name);
        let mut sink =
            DuckDbSink::create(&path, &range(start, end), &schema_ref().columns).unwrap();
        feed(&mut sink, end, start);
        Box::new(sink).finish().unwrap();
        path
    }

    fn update_args(prev_path: &Path, out_path: &Path) -> UpdateArgs {
        UpdateArgs {
            prev_path: prev_path.to_owned(),
            out_path: out_path.to_owned(),
            update_end: None,
        }
    }

    #[test]
    fn malformed_and_incomplete_json_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let prev = dir.path().join("fingerprints.json");
        let out = dir.path().join("out.json");

        let err = update(update_args(&prev, &out)).unwrap_err();
        assert!(
            err.starts_with(&format!("read {}:", prev.display())),
            "{err}"
        );

        std::fs::write(&prev, "{").unwrap();
        let err = update(update_args(&prev, &out)).unwrap_err();
        assert!(err.starts_with(&format!("{}:", prev.display())), "{err}");

        let missing_fingerprints =
            r#"{"window":{"start_height":10,"end_height":11,"blocks":2},"total":0}"#;
        std::fs::write(&prev, missing_fingerprints).unwrap();
        let err = update(update_args(&prev, &out)).unwrap_err();
        assert!(err.contains("missing field `fingerprints`"), "{err}");
        assert!(!out.exists());

        // `end_hash` is the one intentionally optional field for files made before it existed.
        let without_end_hash = r#"{
            "window":{"start_height":10,"end_height":11,"blocks":2},
            "total":0,
            "fingerprints":[]
        }"#;
        assert!(serde_json::from_str::<Fingerprints>(without_end_hash).is_ok());
    }

    #[test]
    fn end_height_defaults_below_tip() {
        assert_eq!(end_height(None, 100), Ok(100 - REORG_SAFETY_BLOCKS));
        assert_eq!(end_height(Some(90), 100), Ok(90));
        assert_eq!(end_height(Some(100), 100), Ok(100));
        let err = end_height(Some(101), 100).unwrap_err();
        assert!(err.contains("above the chain tip"), "{err}");
        let err = end_height(Some(u32::MAX), i32::MAX).unwrap_err();
        assert!(err.contains("does not fit in i32"), "{err}");
    }

    #[test]
    fn next_height_rejects_values_that_cannot_be_extended() {
        assert_eq!(next_height(9), Ok((9, 10)));
        let err = next_height(i32::MAX as u32).unwrap_err();
        assert!(err.contains("cannot be extended"), "{err}");
        let err = next_height(u32::MAX).unwrap_err();
        assert!(err.contains("does not fit in i32"), "{err}");
    }

    #[test]
    fn node_tip_must_contain_the_file_end() {
        assert_eq!(check_tip_contains(9, 9), Ok(()));
        let err = check_tip_contains(8, 9).unwrap_err();
        assert_eq!(err, "no block at height 9 on this node");
    }

    #[test]
    fn scanned_block_must_extend_the_previous_hash() {
        assert_eq!(check_previous_hash(10, "bb", "aa", Some("aa")), Ok(()));
        for actual in [Some("cc"), None] {
            let err = check_previous_hash(10, "bb", "aa", actual).unwrap_err();
            assert!(err.contains("does not build on aa"), "{err}");
            assert!(err.contains("reorganized during the scan"), "{err}");
        }
    }

    #[test]
    fn end_hash_must_match_the_node() {
        assert_eq!(check_end_hash(9, Some("aa"), "aa"), Ok(()));
        let err = check_end_hash(9, Some("aa"), "bb").unwrap_err();
        assert!(err.contains("reorganized past the file's end"), "{err}");
        // Files written before `end_hash` existed only get a warning.
        assert_eq!(check_end_hash(9, None, "bb"), Ok(()));
    }

    /// Fusing a later scan into an earlier file must equal aggregating both ranges at once.
    #[test]
    fn fuse_matches_single_scan() {
        let whole = aggregate(&scan("fuse_whole", 0, 20)).unwrap();
        let mut old = aggregate(&scan("fuse_old", 0, 9)).unwrap();
        fuse(&mut old, &scan("fuse_new", 10, 20)).unwrap();
        assert_eq!(old, whole);
    }

    #[test]
    fn fuse_reports_count_and_block_overflow() {
        let old_db = scan("fuse_overflow_old", 1, 1);
        let new_db = scan("fuse_overflow_new", 1, 1);

        let mut old = aggregate(&old_db).unwrap();
        old.fingerprints[0].n = u64::MAX;
        let err = fuse(&mut old, &new_db).unwrap_err();
        assert!(err.contains("count for fingerprint"), "{err}");
        assert!(err.contains("overflowed u64"), "{err}");

        let mut old = aggregate(&old_db).unwrap();
        old.window.blocks = u64::MAX;
        let err = fuse(&mut old, &new_db).unwrap_err();
        assert_eq!(err, "merged block count overflowed u64");
    }

    /// One known normalized row must produce the website's exact fingerprint state.
    #[test]
    fn aggregate_has_an_independent_fingerprint_oracle() {
        let path = db_path("fingerprint_oracle");
        let columns = &schema_ref().columns;
        let mut x = vec![0.0; columns.len()];
        for (name, value) in [
            ("fp_version", 2.0),
            ("fp_sequence_shape__rbf", 1.0),
            ("h_locktime_shape__none", 1.0),
            ("h_sighash__ALL", 1.0),
            ("input_type__p2wpkh", 1.0),
            ("fp_any_low_r_grinding", 1.0),
            ("fp_input_order__single", 1.0),
        ] {
            let index = columns.iter().position(|column| column == name).unwrap();
            x[index] = value;
        }

        let mut sink = DuckDbSink::create(&path, &range(10, 10), columns).unwrap();
        sink.push(
            1,
            &NormalizedTx {
                block_height: 10,
                x,
            },
            columns,
        )
        .unwrap();
        sink.end_block(&BlockOutcome {
            height: 10,
            hash: "known-hash".into(),
            tx_count: 2,
            rows: 1,
            ..Default::default()
        })
        .unwrap();
        Box::new(sink).finish().unwrap();

        let document = aggregate(&path).unwrap();
        assert_eq!(document.total, 1);
        assert_eq!(document.window.start_height, 10);
        assert_eq!(document.window.end_height, 10);
        assert_eq!(document.window.end_hash.as_deref(), Some("known-hash"));
        assert_eq!(document.fingerprints.len(), 1);
        let fingerprint = &document.fingerprints[0];
        assert_eq!(
            fingerprint.state,
            "2|rbf|none|ALL|p2wpkh|true|none|single|false"
        );
        assert_eq!(fingerprint.n, 1);
        assert_eq!(fingerprint.id, 0);
    }

    #[test]
    fn write_atomic_replaces_existing_file() {
        let path = db_path("atomic_out.json");
        std::fs::write(&path, b"old").unwrap();

        write_atomic(&path, br#"{"total":1}"#).unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), br#"{"total":1}"#);
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_keeps_existing_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.json");
        std::fs::write(&path, b"old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();

        write_atomic(&path, b"new").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_creates_with_umask_default() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let reference = dir.path().join("reference");
        std::fs::write(&reference, b"").unwrap();
        let path = dir.path().join("out.json");

        write_atomic(&path, b"new").unwrap();

        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), mode(&reference));
    }

    #[test]
    fn write_atomic_failure_preserves_destination_and_cleans_temp_file() {
        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("destination");
        std::fs::create_dir(&destination).unwrap();
        let entries_before = std::fs::read_dir(parent.path()).unwrap().count();

        assert!(write_atomic(&destination, b"new").is_err());

        assert!(destination.is_dir());
        assert_eq!(
            std::fs::read_dir(parent.path()).unwrap().count(),
            entries_before,
            "temporary file leaked after persist failed"
        );
    }

    #[test]
    fn write_atomic_reports_missing_parent() {
        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("missing/out.json");
        let err = write_atomic(&destination, b"new").unwrap_err();
        assert!(
            err.starts_with("create temporary file beside"),
            "unexpected error: {err}"
        );
        assert!(!destination.exists());
    }
}
