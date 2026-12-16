//! Write fingerprints.json from the blocks just below the node's tip.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Parser;
use corepc_types::v30::{GetBlockVerboseThree, GetBlockchainInfo};
use jsonrpc::Client;
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::analysis::normalize::NormalizedTx;
use super::analysis::{State, facets};
use super::lookup::{call, client};
use super::{BlockOutcome, Progress, RowSink, analyze_txs, decode_verbose};

/// Recent tip blocks left out because they are most exposed to reorgs.
const REORG_SAFETY_BLOCKS: i64 = 5;

/// Time one RPC call may take. A verbosity-3 block runs to tens of MB.
const RPC_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Parser)]
pub(crate) struct UpdateArgs {
    /// Where to write fingerprints.json. Overwritten if it exists.
    out_path: PathBuf,
    /// Blocks to scan, ending 5 below the tip. Stops early at block 1.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    depth: u32,
}

/// The website's fingerprints.json.
#[derive(Debug, Serialize)]
struct Fingerprints {
    window: Window,
    total: u64,
    unit: &'static str,
    note: &'static str,
    fingerprints: Vec<Fingerprint>,
}

/// The blocks the counts cover.
#[derive(Debug, PartialEq, Serialize)]
struct Window {
    start_height: u32,
    end_height: u32,
    blocks: u64,
}

#[derive(Debug, Serialize)]
struct Fingerprint {
    state: State,
    n: u64,
    id: u64,
    #[serde(flatten)]
    facets: Map<String, Value>,
}

pub(crate) fn update(args: UpdateArgs) -> Result<(), String> {
    let mut tally = Tally::default();
    let window = scan(args.depth, &mut tally)?;
    let bytes = serde_json::to_vec(&document(tally, window)?).map_err(|e| e.to_string())?;
    write_atomic(&args.out_path, &bytes)
}

/// `tally` ranked into the website's document for `window`.
fn document(tally: Tally, window: Window) -> Result<Fingerprints, String> {
    let fingerprints = tally.ranked();
    let total = fingerprints
        .iter()
        .try_fold(0_u64, |total, fp| total.checked_add(fp.n))
        .ok_or("fingerprint total overflowed u64")?;
    Ok(Fingerprints {
        window,
        total,
        // Same as etl/fingerprints.sql.
        unit: "transactions",
        note: "Each record is one fingerprint. Counts are transactions in the window. \
               Values are the collector's column names; sets are joined with +.",
        fingerprints,
    })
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

/// Fingerprint counts keyed by state.
#[derive(Default)]
struct Tally(HashMap<State, Fingerprint>);

impl Tally {
    /// Add `n` txs to `state`, taking its facet fields from `fields` if it is new.
    fn add(
        &mut self,
        state: State,
        n: u64,
        fields: impl FnOnce() -> Map<String, Value>,
    ) -> Result<(), String> {
        match self.0.entry(state) {
            Entry::Occupied(mut e) => {
                let fp = e.get_mut();
                fp.n = fp.n.checked_add(n).ok_or_else(|| {
                    format!("count for fingerprint {:?} overflowed u64", fp.state)
                })?;
            }
            Entry::Vacant(e) => {
                let state = e.key().clone();
                e.insert(Fingerprint {
                    state,
                    n,
                    id: 0,
                    facets: fields(),
                });
            }
        }
        Ok(())
    }

    /// Fingerprints by count descending, then state, with ids in that order.
    fn ranked(self) -> Vec<Fingerprint> {
        let mut ranked: Vec<Fingerprint> = self.0.into_values().collect();
        ranked.sort_by(|a, b| b.n.cmp(&a.n).then_with(|| a.state.cmp(&b.state)));
        for (id, fp) in ranked.iter_mut().enumerate() {
            fp.id = id as u64;
        }
        ranked
    }
}

impl RowSink for Tally {
    fn push(&mut self, _tx_index: i32, norm: &NormalizedTx, _: &[String]) -> Result<(), String> {
        let f = facets(norm);
        self.add(f.state(), 1, || match serde_json::to_value(&f) {
            Ok(Value::Object(fields)) => fields,
            _ => unreachable!("Facets serializes to an object"),
        })
    }

    fn end_block(&mut self, _: &BlockOutcome) -> Result<(), String> {
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<u64, String> {
        Ok(self.0.values().map(|fp| fp.n).sum())
    }
}

/// Count `depth` blocks ending [`REORG_SAFETY_BLOCKS`] below the tip into `tally`,
/// returning the window they cover.
fn scan(depth: u32, tally: &mut Tally) -> Result<Window, String> {
    let client = client(RPC_TIMEOUT)?;
    let info: GetBlockchainInfo = call(&client, "getblockchaininfo", json!([]))?;
    let (start, end) = heights(info.blocks, depth)?;

    let blocks = (end - start + 1) as u64;
    eprintln!("scanning {blocks} block(s) from height {start} to {end}");
    let mut progress = Progress::new(blocks);
    let mut prev_hash: String = call(&client, "getblockhash", json!([start - 1]))?;
    for height in start..=end {
        let (hash, outcome) = scan_block(&client, height, &prev_hash, tally)?;
        progress.record(height, &outcome);
        prev_hash = hash;
    }
    progress.finish();
    // Both heights are at least 1.
    Ok(Window {
        start_height: start as u32,
        end_height: end as u32,
        blocks,
    })
}

/// First and last height to scan below `tip`. Skips genesis, whose coinbase is never counted.
fn heights(tip: i64, depth: u32) -> Result<(i32, i32), String> {
    let end = tip - REORG_SAFETY_BLOCKS;
    if end < 1 {
        return Err(format!(
            "tip {tip} has no blocks {REORG_SAFETY_BLOCKS} below it"
        ));
    }
    let start = (end - i64::from(depth) + 1).max(1);
    let end = i32::try_from(end).map_err(|_| format!("height {end} does not fit in i32"))?;
    Ok((start as i32, end))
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
    let block: GetBlockVerboseThree = call(client, "getblock", json!([hash, 3]))?;
    check_previous_hash(
        height,
        &hash,
        prev_hash,
        block.previous_block_hash.as_deref(),
    )?;
    let (txs, prevouts): (Vec<_>, Vec<_>) = block
        .tx
        .iter()
        .map(|t| decode_verbose(&t.transaction))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::schema_ref;
    use crate::tests::{db_path, feed};

    #[test]
    fn heights_end_below_tip_and_stop_at_block_1() {
        assert_eq!(heights(100, 10), Ok((86, 95)));
        assert_eq!(heights(100, 1), Ok((95, 95)));
        assert_eq!(heights(100, 1000), Ok((1, 95)));
        assert_eq!(heights(6, 3), Ok((1, 1)));
        let err = heights(5, 3).unwrap_err();
        assert!(err.contains("no blocks 5 below"), "{err}");
        let err = heights(i64::from(i32::MAX) + 10, 1).unwrap_err();
        assert!(err.contains("does not fit in i32"), "{err}");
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
    fn document_ranks_and_totals() {
        let mut tally = Tally::default();
        feed(&mut tally, 20, 1);
        let window = Window {
            start_height: 1,
            end_height: 20,
            blocks: 20,
        };
        let doc = document(tally, window).unwrap();
        assert_eq!(doc.total, (1..=20).map(|h| (h % 3) as u64).sum::<u64>());
        assert_eq!(
            doc.total,
            doc.fingerprints.iter().map(|fp| fp.n).sum::<u64>()
        );
        for (id, fp) in doc.fingerprints.iter().enumerate() {
            assert_eq!(fp.id, id as u64);
        }
        assert!(doc.fingerprints.windows(2).all(|w| w[0].n >= w[1].n));
    }

    #[test]
    fn document_reports_total_overflow() {
        let mut tally = Tally::default();
        tally.add("a".into(), u64::MAX, Map::new).unwrap();
        tally.add("b".into(), 1, Map::new).unwrap();
        let window = Window {
            start_height: 1,
            end_height: 1,
            blocks: 1,
        };
        assert_eq!(
            document(tally, window).unwrap_err(),
            "fingerprint total overflowed u64"
        );
    }

    /// One known normalized row must produce the website's exact fingerprint.
    #[test]
    fn tally_has_an_independent_fingerprint_oracle() {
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

        let mut tally = Tally::default();
        tally
            .push(1, &NormalizedTx { block_height: 1, x }, columns)
            .unwrap();
        let window = Window {
            start_height: 1,
            end_height: 1,
            blocks: 1,
        };
        let document = document(tally, window).unwrap();

        assert_eq!(document.total, 1);
        assert_eq!(document.fingerprints.len(), 1);
        let fingerprint = &document.fingerprints[0];
        assert_eq!(
            fingerprint.state,
            "2|rbf|none|ALL|p2wpkh|true|none|single|false"
        );
        assert_eq!(fingerprint.n, 1);
        assert_eq!(fingerprint.id, 0);
        assert_eq!(fingerprint.facets["family"], "p2wpkh");
        assert_eq!(fingerprint.facets["input_order"], "single");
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
