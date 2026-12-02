mod analysis;
mod lookup;
mod update;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use analysis::normalize::{INT_COLUMNS, NormalizedTx};
use analysis::{
    BlockTxContext, Facets, analyze_tx, bitcoin_tx_from_bytes, facets, normalize_tx,
    prevouts_from_kernel_coins, schema, schema_ref,
};
use bitcoinkernel::{
    BlockTreeEntry, ChainType, ChainstateManager, ChainstateManagerBuilder, Context,
    ContextBuilder, prelude::*,
};
use clap::{Args, Parser, Subcommand, ValueEnum};
use duckdb::arrow::array::{ArrayRef, BooleanArray, Int32Array};
use duckdb::arrow::datatypes::{DataType, Field, Schema};
use duckdb::arrow::record_batch::RecordBatch;
use duckdb::{Connection, params};
use rayon::prelude::*;
use serde::Deserialize;

/// Deserializes from the `chain` names Bitcoin Core's RPC reports.
#[derive(Debug, Clone, Copy, ValueEnum, serde::Deserialize)]
enum CliChainType {
    #[serde(rename = "main")]
    Mainnet,
    // There is no testnet4 variant; only `update`'s temporary scan file records it.
    #[serde(rename = "test", alias = "testnet4")]
    Testnet,
    #[serde(rename = "signet")]
    Signet,
    #[serde(rename = "regtest")]
    Regtest,
}

impl From<CliChainType> for ChainType {
    fn from(value: CliChainType) -> Self {
        match value {
            CliChainType::Mainnet => ChainType::Mainnet,
            CliChainType::Testnet => ChainType::Testnet,
            CliChainType::Signet => ChainType::Signet,
            CliChainType::Regtest => ChainType::Regtest,
        }
    }
}

/// How often the scan prints a progress line. A full-chain walk runs for hours,
/// so silence is indistinguishable from a hang.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);

/// Rows buffered before a commit. Matches DuckDB's row-group size, since each
/// commit closes the open row group and smaller commits leave them half full.
const COMMIT_ROWS: usize = 122_880;

/// Longest stretch between commits. Early blocks are coinbase-only and write no
/// rows, so the row threshold alone could leave hours of work uncommitted.
const COMMIT_INTERVAL: Duration = Duration::from_secs(60);

/// Bitcoin tx fingerprint scanner and feature normalizer.
#[derive(Debug, Parser)]
#[command(name = "kernel-playground", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start a new scan from the tip down, writing it to a new DuckDB file.
    Start(StartArgs),
    /// Continue an unfinished scan where its last commit left off.
    Resume(ResumeArgs),
    /// Scan blocks after an existing fingerprints.json and write the merged result.
    Update(update::UpdateArgs),
    /// Print the normalized feature column schema as JSON.
    Schema,
    /// Print a txid's fingerprint facets from bitcoind's RPC as JSON.
    ///
    /// Under CGI it takes the txid from the last segment of `PATH_INFO` and
    /// writes an HTTP response instead.
    Lookup { txid: Option<String> },
}

/// Where the node's data and the scan file live. Machine paths, so they are
/// passed on every run rather than stored with the scan.
#[derive(Debug, Args)]
struct NodeArgs {
    /// Path to a Bitcoin Core data directory readable by libbitcoinkernel.
    data_dir: String,
    /// DuckDB file holding the scan.
    db: PathBuf,
    /// Optional override for the blocks directory (defaults to `<data_dir>/blocks`).
    #[arg(long)]
    blocks_dir: Option<String>,
}

#[derive(Debug, Parser)]
struct StartArgs {
    #[command(flatten)]
    node: NodeArgs,
    /// How many blocks to scan back from the tip (inclusive of tip).
    /// Omit to scan all the way to genesis.
    #[arg(long, conflicts_with_all = ["start_height", "end_height"])]
    depth: Option<u32>,
    /// Lowest height to scan (inclusive). Defaults to genesis.
    #[arg(long)]
    start_height: Option<u32>,
    /// Highest height to scan (inclusive). Defaults to the tip.
    #[arg(long)]
    end_height: Option<u32>,
    /// Network the data directory belongs to.
    #[arg(long, value_enum, default_value_t = CliChainType::Regtest)]
    chain: CliChainType,
}

#[derive(Debug, Parser)]
struct ResumeArgs {
    #[command(flatten)]
    node: NodeArgs,
}

fn main() -> ExitCode {
    if let Err(err) = run() {
        eprintln!("error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run() -> Result<(), String> {
    match Cli::parse().command {
        Command::Start(args) => run_start(args),
        Command::Resume(args) => run_resume(args),
        Command::Update(args) => update::update(args),
        Command::Schema => {
            let schema = schema();
            println!(
                "{}",
                serde_json::to_string_pretty(&schema)
                    .map_err(|e| format!("serialize schema: {e}"))?
            );
            Ok(())
        }
        Command::Lookup { txid } => {
            if std::env::var_os("GATEWAY_INTERFACE").is_some() {
                lookup::cgi();
                return Ok(());
            }
            let txid = txid.ok_or("usage: lookup TXID")?;
            let body = lookup::lookup(&txid.to_lowercase()).map_err(|f| f.to_string())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&body).map_err(|e| format!("serialize: {e}"))?
            );
            Ok(())
        }
    }
}

/// The parts of a `getrawtransaction` verbosity 2 result that [`analyze_verbose`] reads.
#[derive(Debug, Deserialize)]
struct VerboseTx {
    hex: String,
    vin: Vec<VerboseTxIn>,
}

#[derive(Debug, Deserialize)]
struct VerboseTxIn {
    prevout: Option<VerbosePrevout>,
}

#[derive(Debug, Deserialize)]
struct VerbosePrevout {
    /// BTC, as bitcoind prints it.
    value: f64,
    #[serde(rename = "scriptPubKey")]
    script_pubkey: VerboseScript,
}

#[derive(Debug, Deserialize)]
struct VerboseScript {
    hex: String,
}

/// Fingerprint facets of `verbose`, with its locktime judged against `block_height`.
///
/// Every input needs `vin[].prevout`.
fn analyze_verbose(verbose: &VerboseTx, block_height: i32) -> Result<Facets, String> {
    let (tx, prevouts) = decode_verbose(verbose)?;
    if tx.is_coinbase() {
        return Err("coinbase txs have no fingerprint".into());
    }
    let analysis = analyze_tx(&tx, &prevouts, block_height, "", &BlockTxContext::default())?;
    Ok(facets(&normalize_tx(&analysis)))
}

/// `verbose`'s tx and the outputs its inputs spend, none for a coinbase.
///
/// Every other tx needs `vin[].prevout` on each input.
fn decode_verbose(
    verbose: &VerboseTx,
) -> Result<(bitcoin::Transaction, Vec<bitcoin::TxOut>), String> {
    let bytes = hex::decode(&verbose.hex).map_err(|e| format!("tx hex: {e}"))?;
    let tx = bitcoin_tx_from_bytes(&bytes)?;
    if tx.is_coinbase() {
        return Ok((tx, Vec::new()));
    }
    if verbose.vin.len() != tx.input.len() {
        return Err(format!(
            "{} vin entries for {} inputs",
            verbose.vin.len(),
            tx.input.len()
        ));
    }
    let prevouts = verbose
        .vin
        .iter()
        .enumerate()
        .map(|(i, vin)| {
            let p = vin
                .prevout
                .as_ref()
                .ok_or(format!("input {i} has no prevout"))?;
            Ok(bitcoin::TxOut {
                // Display of an f64 never uses an exponent, so this parses bitcoind's 8 decimals exactly.
                value: bitcoin::Amount::from_btc(p.value)
                    .map_err(|e| format!("input {i} value: {e}"))?,
                script_pubkey: bitcoin::ScriptBuf::from_bytes(
                    hex::decode(&p.script_pubkey.hex)
                        .map_err(|e| format!("input {i} script: {e}"))?,
                ),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok((tx, prevouts))
}

fn create_context(chain: ChainType) -> Result<Arc<Context>, String> {
    ContextBuilder::new()
        .chain_type(chain)
        .build()
        .map(Arc::new)
        .map_err(|e| format!("failed to build kernel context: {e}"))
}

fn run_start(args: StartArgs) -> Result<(), String> {
    if matches!(args.depth, Some(0)) {
        return Err("depth must be >= 1 (omit --depth to scan to genesis)".into());
    }
    if let (Some(start), Some(end)) = (args.start_height, args.end_height)
        && start > end
    {
        return Err(format!(
            "--start-height {start} is above --end-height {end}"
        ));
    }
    // Checked before spending minutes importing blocks.
    if args.node.db.exists() {
        return Err(already_started(&args.node));
    }

    let context = create_context(args.chain.into())?;
    let chainman = load_chainman(&context, &args.node)?;
    let tip_height = tip_height(&chainman)?;
    let end_height = match args.end_height {
        Some(end) if end as i64 > tip_height as i64 => {
            return Err(format!(
                "--end-height {end} is above the chain tip {tip_height}"
            ));
        }
        Some(end) => end as i32,
        None => tip_height,
    };
    let start_height = match (args.depth, args.start_height) {
        (Some(depth), _) => {
            let chain_len = tip_height as i64 + 1;
            if depth as i64 > chain_len {
                return Err(format!(
                    "--depth {depth} is longer than the chain ({chain_len} blocks)"
                ));
            }
            tip_height - (depth as i32 - 1)
        }
        (None, Some(start)) if start as i64 > end_height as i64 => {
            return Err(format!(
                "--start-height {start} is above the end height {end_height}"
            ));
        }
        (None, Some(start)) => start as i32,
        (None, None) => 0,
    };

    let range = ScanRange {
        chain: args.chain,
        start_height,
        end_height,
    };
    let sink = DuckDbSink::create(&args.node.db, &range, &schema_ref().columns)?;
    walk(
        &chainman,
        end_height,
        start_height,
        Box::new(sink),
        &args.node.db,
    )
}

fn already_started(node: &NodeArgs) -> String {
    format!(
        "{} already holds a scan; continue it with `resume {} {}`",
        node.db.display(),
        node.data_dir,
        node.db.display()
    )
}

fn run_resume(args: ResumeArgs) -> Result<(), String> {
    let (sink, state) = DuckDbSink::open(&args.node.db, &schema_ref().columns)?;

    let context = create_context(state.range.chain.into())?;
    let chainman = load_chainman(&context, &args.node)?;
    let tip_height = tip_height(&chainman)?;
    if tip_height < state.range.end_height {
        return Err(format!(
            "chain tip {tip_height} is below the scan's end height {}",
            state.range.end_height
        ));
    }

    let from = match &state.lowest_done {
        Some((height, hash)) => {
            // A wrong data_dir would silently mix chains; the stored hash catches it.
            let entry = chainman
                .active_chain()
                .at_height(*height as usize)
                .ok_or_else(|| format!("no block at height {height} on this node"))?;
            let node_hash = entry.block_hash().to_string();
            if node_hash != *hash {
                return Err(format!(
                    "block {height} is {node_hash} on this node but {hash} in {}; wrong data_dir?",
                    args.node.db.display()
                ));
            }
            height - 1
        }
        None => state.range.end_height,
    };
    walk(
        &chainman,
        from,
        state.range.start_height,
        Box::new(sink),
        &args.node.db,
    )
}

fn load_chainman(context: &Context, node: &NodeArgs) -> Result<ChainstateManager, String> {
    let blocks_dir = node
        .blocks_dir
        .clone()
        .unwrap_or_else(|| format!("{}/blocks", node.data_dir));
    let chainman = ChainstateManagerBuilder::new(context, &node.data_dir, &blocks_dir)
        .map_err(|e| format!("chainstate manager builder: {e}"))?
        .build()
        .map_err(|e| format!("chainstate manager build: {e}"))?;
    chainman
        .import_blocks()
        .map_err(|e| format!("import_blocks: {e}"))?;
    Ok(chainman)
}

fn tip_height(chainman: &ChainstateManager) -> Result<i32, String> {
    chainman
        .best_entry()
        .map(|tip| tip.height())
        .ok_or_else(|| "no best block entry (empty chain?)".to_string())
}

/// Analyze blocks from `from` down to `to` (both inclusive) into `sink`.
fn walk(
    chainman: &ChainstateManager,
    from: i32,
    to: i32,
    mut sink: Box<dyn RowSink>,
    db: &Path,
) -> Result<(), String> {
    let chain = chainman.active_chain();
    let mut entry = chain
        .at_height(from as usize)
        .ok_or_else(|| format!("no block at height {from} on this node"))?;

    eprintln!(
        "scanning {} block(s) from height {} to {} ({})",
        from - to + 1,
        to,
        from,
        entry.block_hash()
    );

    let total_blocks = (from - to + 1) as u64;
    let mut progress = Progress::new(total_blocks);

    loop {
        let height = entry.height();
        if height < to {
            break;
        }

        let outcome = analyze_block(chainman, &entry, sink.as_mut())?;
        sink.end_block(&outcome)?;
        progress.record(height, &outcome);

        if height == 0 {
            break;
        }
        entry = match entry.prev() {
            Some(prev) => prev,
            None => break,
        };
    }

    let rows = sink.finish()?;
    progress.finish();
    eprintln!("wrote {} ({rows} rows)", db.display());
    Ok(())
}

/// Periodic scan progress on stderr, plus a skipped-tx tally.
///
/// Skipped transactions are counted rather than printed one by one: a bad run
/// could otherwise emit millions of lines, and the analysis now runs on rayon
/// threads where those prints would interleave.
struct Progress {
    total_blocks: u64,
    blocks: u64,
    rows: u64,
    skipped: u64,
    first_error: Option<String>,
    started: Instant,
    last_print: Instant,
}

impl Progress {
    fn new(total_blocks: u64) -> Self {
        let now = Instant::now();
        Self {
            total_blocks,
            blocks: 0,
            rows: 0,
            skipped: 0,
            first_error: None,
            started: now,
            last_print: now,
        }
    }

    fn record(&mut self, height: i32, outcome: &BlockOutcome) {
        self.blocks += 1;
        self.rows += outcome.rows;
        self.skipped += outcome.skipped;
        if self.first_error.is_none() {
            self.first_error.clone_from(&outcome.first_error);
        }

        if self.last_print.elapsed() >= PROGRESS_INTERVAL {
            self.print(height);
            self.last_print = Instant::now();
        }
    }

    fn print(&self, height: i32) {
        let elapsed = self.started.elapsed().as_secs_f64();
        let bps = if elapsed > 0.0 {
            self.blocks as f64 / elapsed
        } else {
            0.0
        };
        // Blocks remaining at the current rate; the walk runs tip-to-genesis, so
        // `height` alone does not say how much is left.
        let eta = if bps > 0.0 {
            format_duration(((self.total_blocks - self.blocks) as f64 / bps) as u64)
        } else {
            "?".to_string()
        };
        eprintln!(
            "  height {height}: {}/{} blocks, {} rows, {:.1} blocks/s, eta {eta}",
            self.blocks, self.total_blocks, self.rows, bps
        );
    }

    fn finish(&self) {
        let elapsed = self.started.elapsed().as_secs_f64();
        eprintln!(
            "scanned {} block(s), {} tx in {} ({:.1} blocks/s)",
            self.blocks,
            self.rows,
            format_duration(elapsed as u64),
            if elapsed > 0.0 {
                self.blocks as f64 / elapsed
            } else {
                0.0
            }
        );
        if self.skipped > 0 {
            eprintln!(
                "warn: skipped {} tx that failed analysis; first was {}",
                self.skipped,
                self.first_error.as_deref().unwrap_or("unknown")
            );
        }
    }
}

fn format_duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}h{m:02}m")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

/// Destination for normalized feature rows.
///
/// One implementation per output format; `walk` holds it boxed so adding a
/// format is a new impl rather than a change to the block walk.
trait RowSink {
    /// Accept one row. `columns` is the feature schema `norm.x` is aligned with.
    fn push(
        &mut self,
        tx_index: i32,
        norm: &NormalizedTx,
        columns: &[String],
    ) -> Result<(), String>;

    /// Mark `block` done. Every row pushed since the previous call belongs to it.
    fn end_block(&mut self, block: &BlockOutcome) -> Result<(), String>;

    /// Flush anything buffered and close the output, returning rows written.
    fn finish(self: Box<Self>) -> Result<u64, String>;
}

/// The heights a scan covers, fixed when it starts.
#[derive(Debug, Clone, Copy)]
struct ScanRange {
    chain: CliChainType,
    start_height: i32,
    end_height: i32,
}

/// What a resume needs from an existing scan file.
#[derive(Debug)]
struct ResumeState {
    range: ScanRange,
    /// Lowest done block and its hash; `None` if no block was committed yet.
    lowest_done: Option<(i32, String)>,
}

/// Column-major staging buffer for the next `txs` commit.
struct RowBuffer {
    block_height: Vec<i32>,
    tx_index: Vec<i32>,
    int_names: Vec<String>,
    int_cols: Vec<Vec<i32>>,
    bool_names: Vec<String>,
    bool_cols: Vec<Vec<bool>>,
}

impl RowBuffer {
    fn new(columns: &[String]) -> Self {
        let (int_names, bool_names): (Vec<String>, Vec<String>) = columns
            .iter()
            .cloned()
            .partition(|name| INT_COLUMNS.contains(&name.as_str()));
        let int_cols = vec![Vec::new(); int_names.len()];
        let bool_cols = vec![Vec::new(); bool_names.len()];
        Self {
            block_height: Vec::new(),
            tx_index: Vec::new(),
            int_names,
            int_cols,
            bool_names,
            bool_cols,
        }
    }

    fn len(&self) -> usize {
        self.block_height.len()
    }

    /// `txs` columns as (name, DuckDB type), in table order.
    ///
    /// The appender maps record-batch columns by position, so this order must
    /// match [`RowBuffer::take_batch`].
    fn sql_columns(&self) -> Vec<(String, &'static str)> {
        let mut cols = vec![
            ("block_height".to_string(), "INTEGER"),
            ("tx_index".to_string(), "INTEGER"),
        ];
        cols.extend(self.int_names.iter().map(|n| (n.clone(), "INTEGER")));
        cols.extend(self.bool_names.iter().map(|n| (n.clone(), "BOOLEAN")));
        cols
    }

    fn push(
        &mut self,
        tx_index: i32,
        norm: &NormalizedTx,
        columns: &[String],
    ) -> Result<(), String> {
        if norm.x.len() != columns.len() {
            return Err(format!(
                "feature width {} != schema {}",
                norm.x.len(),
                columns.len()
            ));
        }
        self.block_height.push(norm.block_height);
        self.tx_index.push(tx_index);

        let (mut int_i, mut bool_i) = (0, 0);
        for (name, value) in columns.iter().zip(norm.x.iter()) {
            if INT_COLUMNS.contains(&name.as_str()) {
                self.int_cols[int_i].push(*value as i32);
                int_i += 1;
            } else {
                self.bool_cols[bool_i].push(*value != 0.0);
                bool_i += 1;
            }
        }
        Ok(())
    }

    /// Drain the buffered rows into a record batch, leaving the buffer empty and reusable.
    fn take_batch(&mut self) -> Result<RecordBatch, String> {
        let mut arrays: Vec<ArrayRef> = vec![
            Arc::new(Int32Array::from(std::mem::take(&mut self.block_height))),
            Arc::new(Int32Array::from(std::mem::take(&mut self.tx_index))),
        ];
        for values in &mut self.int_cols {
            arrays.push(Arc::new(Int32Array::from(std::mem::take(values))));
        }
        for values in &mut self.bool_cols {
            arrays.push(Arc::new(BooleanArray::from(std::mem::take(values))));
        }
        let fields: Vec<Field> = self
            .sql_columns()
            .into_iter()
            .map(|(name, ty)| {
                let ty = if ty == "BOOLEAN" {
                    DataType::Boolean
                } else {
                    DataType::Int32
                };
                Field::new(name, ty, false)
            })
            .collect();
        RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays)
            .map_err(|e| format!("record batch: {e}"))
    }
}

/// Writes a scan to a DuckDB file, committing whole blocks at a time.
///
/// A block's `blocks` row commits in the same transaction as its `txs` rows, so
/// a block is done exactly when its rows are durable, and a killed run loses
/// only the uncommitted tail.
struct DuckDbSink {
    conn: Connection,
    rows: RowBuffer,
    blocks: Vec<BlockOutcome>,
    commit_rows: usize,
    last_commit: Instant,
    written: u64,
}

/// Quote a column name; some features contain `|`.
fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

impl DuckDbSink {
    /// Create `path` holding a new, empty scan over `range`.
    fn create(path: &Path, range: &ScanRange, columns: &[String]) -> Result<Self, String> {
        if path.exists() {
            return Err(format!("{} already exists", path.display()));
        }
        let conn = Connection::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let rows = RowBuffer::new(columns);
        let txs_columns = rows
            .sql_columns()
            .iter()
            .map(|(name, ty)| format!("{} {ty} NOT NULL", ident(name)))
            .collect::<Vec<_>>()
            .join(", ");
        let chain = range
            .chain
            .to_possible_value()
            .expect("chain variants are not skipped");
        // The scan row commits on its own, so a run killed before its first
        // block commit still leaves a resumable file.
        conn.execute_batch(&format!(
            "BEGIN;
             CREATE TABLE scan (
                 chain VARCHAR NOT NULL,
                 start_height INTEGER NOT NULL,
                 end_height INTEGER NOT NULL,
                 duckdb_version VARCHAR NOT NULL,
                 started_at TIMESTAMPTZ NOT NULL DEFAULT current_timestamp
             );
             CREATE TABLE blocks (
                 height INTEGER NOT NULL,
                 hash VARCHAR NOT NULL,
                 tx_count INTEGER NOT NULL,
                 \"rows\" INTEGER NOT NULL,
                 skipped INTEGER NOT NULL
             );
             CREATE TABLE txs ({txs_columns});
             INSERT INTO scan (chain, start_height, end_height, duckdb_version)
                 VALUES ('{}', {}, {}, version());
             COMMIT;",
            chain.get_name(),
            range.start_height,
            range.end_height
        ))
        .map_err(|e| format!("create tables: {e}"))?;
        Ok(Self::with(conn, rows))
    }

    /// Open the unfinished scan in `path` for resuming.
    ///
    /// Refuses a file whose `txs` columns differ from `columns`, whose done
    /// blocks are not one contiguous run down from the end height, or whose
    /// scan is already complete.
    fn open(path: &Path, columns: &[String]) -> Result<(Self, ResumeState), String> {
        // `Connection::open` would silently create a fresh file.
        if !path.exists() {
            return Err(format!(
                "{} does not exist; start a scan with `start`",
                path.display()
            ));
        }
        let conn = Connection::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let rows = RowBuffer::new(columns);

        let (chain, start_height, end_height): (String, i32, i32) = conn
            .query_row(
                "SELECT chain, start_height, end_height FROM scan",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|e| format!("read scan: {e}"))?;
        let chain = CliChainType::from_str(&chain, false)
            .map_err(|e| format!("stored chain {chain:?}: {e}"))?;
        let range = ScanRange {
            chain,
            start_height,
            end_height,
        };

        let mut stmt = conn
            .prepare(
                "SELECT column_name, data_type FROM information_schema.columns
                 WHERE table_name = 'txs' ORDER BY ordinal_position",
            )
            .map_err(|e| format!("read txs columns: {e}"))?;
        let stored: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .and_then(|it| it.collect())
            .map_err(|e| format!("read txs columns: {e}"))?;
        drop(stmt);
        let expected = rows.sql_columns();
        let same = stored.len() == expected.len()
            && stored
                .iter()
                .zip(&expected)
                .all(|((name, ty), (want_name, want_ty))| name == want_name && ty == want_ty);
        if !same {
            return Err(format!(
                "{} was written with a different feature schema ({} columns, this binary has {}); start a new scan file",
                path.display(),
                stored.len(),
                expected.len()
            ));
        }

        let (min, max, count, distinct): (Option<i32>, Option<i32>, i64, i64) = conn
            .query_row(
                "SELECT min(height), max(height), count(*), count(DISTINCT height) FROM blocks",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .map_err(|e| format!("read blocks: {e}"))?;
        let lowest_done = match (min, max) {
            (Some(min), Some(max)) => {
                let contiguous = max == end_height
                    && count == distinct
                    && count == (end_height - min + 1) as i64;
                if !contiguous {
                    return Err(format!(
                        "{}: done blocks are not one contiguous run down from height {end_height}",
                        path.display()
                    ));
                }
                if min == start_height {
                    return Err(format!("{}: scan is already complete", path.display()));
                }
                let hash: String = conn
                    .query_row("SELECT hash FROM blocks WHERE height = ?", [min], |r| {
                        r.get(0)
                    })
                    .map_err(|e| format!("read block {min}: {e}"))?;
                Some((min, hash))
            }
            _ => None,
        };

        Ok((Self::with(conn, rows), ResumeState { range, lowest_done }))
    }

    fn with(conn: Connection, rows: RowBuffer) -> Self {
        Self {
            conn,
            rows,
            blocks: Vec::new(),
            commit_rows: COMMIT_ROWS,
            last_commit: Instant::now(),
            written: 0,
        }
    }

    /// Commit buffered rows together with the blocks they came from.
    fn commit(&mut self) -> Result<(), String> {
        if self.blocks.is_empty() {
            return Ok(());
        }
        let n = self.rows.len();
        let batch = self.rows.take_batch()?;
        // On error the transaction stays open and is discarded when the
        // connection drops, so a failed commit leaves nothing behind.
        self.conn
            .execute_batch("BEGIN")
            .map_err(|e| format!("begin: {e}"))?;
        {
            let mut txs = self
                .conn
                .appender("txs")
                .map_err(|e| format!("txs appender: {e}"))?;
            if n > 0 {
                txs.append_record_batch(batch)
                    .map_err(|e| format!("append txs: {e}"))?;
            }
            // Drop discards flush errors, so flush explicitly.
            txs.flush().map_err(|e| format!("flush txs: {e}"))?;

            let mut blocks = self
                .conn
                .appender("blocks")
                .map_err(|e| format!("blocks appender: {e}"))?;
            for b in self.blocks.drain(..) {
                blocks
                    .append_row(params![
                        b.height,
                        b.hash,
                        b.tx_count as i32,
                        b.rows as i32,
                        b.skipped as i32
                    ])
                    .map_err(|e| format!("append block {}: {e}", b.height))?;
            }
            blocks.flush().map_err(|e| format!("flush blocks: {e}"))?;
        }
        self.conn
            .execute_batch("COMMIT")
            .map_err(|e| format!("commit: {e}"))?;
        self.written += n as u64;
        self.last_commit = Instant::now();
        Ok(())
    }
}

impl RowSink for DuckDbSink {
    fn push(
        &mut self,
        tx_index: i32,
        norm: &NormalizedTx,
        columns: &[String],
    ) -> Result<(), String> {
        self.rows.push(tx_index, norm, columns)
    }

    fn end_block(&mut self, block: &BlockOutcome) -> Result<(), String> {
        self.blocks.push(block.clone());
        if self.rows.len() >= self.commit_rows || self.last_commit.elapsed() >= COMMIT_INTERVAL {
            self.commit()?;
        }
        Ok(())
    }

    /// Commit the tail and checkpoint, leaving a single file with no WAL.
    fn finish(mut self: Box<Self>) -> Result<u64, String> {
        self.commit()?;
        self.conn
            .execute_batch("CHECKPOINT")
            .map_err(|e| format!("checkpoint: {e}"))?;
        Ok(self.written)
    }
}

fn analyze_block(
    chainman: &ChainstateManager,
    entry: &BlockTreeEntry<'_>,
    sink: &mut dyn RowSink,
) -> Result<BlockOutcome, String> {
    let height = entry.height();
    let block_hash = entry.block_hash().to_string();
    let block = chainman
        .read_block_data(entry)
        .map_err(|e| format!("read_block_data at {height}: {e}"))?;

    let spent = if height == 0 {
        None
    } else {
        Some(
            chainman
                .read_spent_outputs(entry)
                .map_err(|e| format!("read_spent_outputs at {height}: {e}"))?,
        )
    };

    let mut txs = Vec::with_capacity(block.transaction_count());
    for (tx_index, kernel_tx) in block.transactions().enumerate() {
        let bytes = kernel_tx
            .consensus_encode()
            .map_err(|e| format!("tx encode {block_hash}:{tx_index}: {e}"))?;
        let tx = bitcoin_tx_from_bytes(&bytes)?;
        txs.push(tx);
    }

    // Kernel handles are FFI-bound and not `Send`, so prevouts are pulled out
    // here, on this thread, before any parallel work starts.
    let mut prevouts: Vec<Vec<bitcoin::TxOut>> = Vec::with_capacity(txs.len());
    for (tx_index, tx) in txs.iter().enumerate() {
        if tx.is_coinbase() {
            prevouts.push(Vec::new());
            continue;
        }
        let spent = spent
            .as_ref()
            .ok_or_else(|| format!("missing spent outputs for non-genesis block {height}"))?;
        let spent_index = tx_index
            .checked_sub(1)
            .ok_or_else(|| format!("non-coinbase tx at index 0 in block {height}"))?;
        let tx_spent = spent
            .transaction_spent_outputs(spent_index)
            .map_err(|e| format!("tx spent outputs {block_hash}:{tx_index}: {e}"))?;

        let coin_pairs: Vec<(i64, Vec<u8>)> = tx_spent
            .coins()
            .map(|coin| {
                let out = coin.output();
                (out.value(), out.script_pubkey().to_bytes())
            })
            .collect();

        if coin_pairs.len() != tx.input.len() {
            return Err(format!(
                "prevout count mismatch at {block_hash}:{tx_index}: {} coins vs {} inputs",
                coin_pairs.len(),
                tx.input.len()
            ));
        }
        prevouts.push(prevouts_from_kernel_coins(coin_pairs)?);
    }

    analyze_txs(height, block_hash, &txs, &prevouts, sink)
}

/// Analyze a block's txs, with `prevouts[i]` the outputs spent by `txs[i]`, into `sink`.
fn analyze_txs(
    height: i32,
    block_hash: String,
    txs: &[bitcoin::Transaction],
    prevouts: &[Vec<bitcoin::TxOut>],
    sink: &mut dyn RowSink,
) -> Result<BlockOutcome, String> {
    let block_ctxs = build_cpfp_context(txs);

    // Analysis is pure over owned data, so it fans out across the block's txs.
    // `collect` keeps rows in block order. Coinbase txs are built by pool
    // software rather than a wallet, so they are not part of the output.
    let rows: Vec<Result<(i32, NormalizedTx), String>> = txs
        .par_iter()
        .zip(prevouts.par_iter())
        .zip(block_ctxs.par_iter())
        .enumerate()
        .filter(|(_, ((tx, _), _))| !tx.is_coinbase())
        .map(|(tx_index, ((tx, prevouts), block_ctx))| {
            match analyze_tx(tx, prevouts, height, &block_hash, block_ctx) {
                Ok(analysis) => Ok((tx_index as i32, normalize_tx(&analysis))),
                // Reported back to the caller rather than printed here: this
                // closure runs on rayon threads, where prints interleave.
                Err(err) => Err(format!("tx {block_hash}:{tx_index}: {err}")),
            }
        })
        .collect();

    let mut outcome = BlockOutcome {
        height,
        tx_count: txs.len() as u64,
        hash: block_hash,
        ..Default::default()
    };
    for row in &rows {
        match row {
            Ok((tx_index, norm)) => {
                sink.push(*tx_index, norm, &schema_ref().columns)?;
                outcome.rows += 1;
            }
            Err(err) => {
                outcome.skipped += 1;
                if outcome.first_error.is_none() {
                    outcome.first_error = Some(err.clone());
                }
            }
        }
    }

    Ok(outcome)
}

/// What one block contributed to the scan.
#[derive(Debug, Default, Clone)]
struct BlockOutcome {
    height: i32,
    hash: String,
    /// Every tx in the block, coinbase included.
    tx_count: u64,
    rows: u64,
    skipped: u64,
    /// One sample error, so a run can show *why* txs are being skipped without
    /// emitting a line per failure.
    first_error: Option<String>,
}

fn build_cpfp_context(txs: &[bitcoin::Transaction]) -> Vec<BlockTxContext> {
    let txid_to_index: HashMap<bitcoin::Txid, usize> = txs
        .iter()
        .enumerate()
        .map(|(i, tx)| (tx.compute_txid(), i))
        .collect();

    let mut parents_with_child: HashSet<usize> = HashSet::new();
    let mut children_with_parent: HashSet<usize> = HashSet::new();

    for (child_idx, tx) in txs.iter().enumerate() {
        if tx.is_coinbase() {
            continue;
        }
        for input in &tx.input {
            if let Some(&parent_idx) = txid_to_index.get(&input.previous_output.txid)
                && parent_idx < child_idx
            {
                parents_with_child.insert(parent_idx);
                children_with_parent.insert(child_idx);
            }
        }
    }

    (0..txs.len())
        .map(|i| BlockTxContext {
            spends_same_block_parent: children_with_parent.contains(&i),
            has_same_block_child: parents_with_child.contains(&i),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthetic normalized row; `x` must be schema-wide.
    fn row(height: i32, i: usize, columns: &[String]) -> NormalizedTx {
        let x = columns
            .iter()
            .enumerate()
            .map(|(j, name)| {
                if name == "fp_version" {
                    2.0
                } else if (i + j).is_multiple_of(3) {
                    1.0
                } else {
                    0.0
                }
            })
            .collect();
        NormalizedTx {
            block_height: height,
            x,
        }
    }

    /// Fresh path for one test's scan file; tests run in parallel, so each uses its own name.
    pub(crate) fn db_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("kp_duckdb_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{name}.duckdb"));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("duckdb.wal"));
        path
    }

    pub(crate) fn range(start_height: i32, end_height: i32) -> ScanRange {
        ScanRange {
            chain: CliChainType::Regtest,
            start_height,
            end_height,
        }
    }

    /// Rows per synthetic block: some blocks write none, like coinbase-only ones.
    fn rows_in(height: i32) -> usize {
        (height % 3) as usize
    }

    /// Feed blocks `from` down to `to`, the way `walk` drives the sink.
    pub(crate) fn feed(sink: &mut dyn RowSink, from: i32, to: i32) {
        let columns = &schema_ref().columns;
        for height in (to..=from).rev() {
            let n = rows_in(height);
            for i in 0..n {
                // tx_index 0 is the coinbase, which is never written.
                sink.push(i as i32 + 1, &row(height, i, columns), columns)
                    .unwrap();
            }
            sink.end_block(&BlockOutcome {
                height,
                hash: format!("hash{height}"),
                tx_count: n as u64 + 1,
                rows: n as u64,
                ..Default::default()
            })
            .unwrap();
        }
    }

    fn count(path: &Path, sql: &str) -> i64 {
        Connection::open(path)
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    /// A scan killed after a few commits and resumed must equal one that ran straight through.
    #[test]
    fn resume_matches_uninterrupted_run() {
        let columns = &schema_ref().columns;
        let whole = db_path("whole");
        let mut sink = DuckDbSink::create(&whole, &range(0, 20), columns).unwrap();
        feed(&mut sink, 20, 0);
        Box::new(sink).finish().unwrap();

        let split = db_path("split");
        let mut sink = DuckDbSink::create(&split, &range(0, 20), columns).unwrap();
        sink.commit_rows = 4;
        feed(&mut sink, 20, 9);
        drop(sink); // killed: the uncommitted tail is lost

        let (mut sink, state) = DuckDbSink::open(&split, columns).unwrap();
        let (lowest, hash) = state.lowest_done.expect("some blocks committed");
        assert!(
            lowest > 9,
            "the tail after the last commit must not be done"
        );
        assert_eq!(hash, format!("hash{lowest}"));
        feed(&mut sink, lowest - 1, 0);
        Box::new(sink).finish().unwrap();

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "ATTACH '{}' AS a (READ_ONLY); ATTACH '{}' AS b (READ_ONLY);",
            whole.display(),
            split.display()
        ))
        .unwrap();
        for table in ["txs", "blocks"] {
            let diff: i64 = conn
                .query_row(
                    &format!(
                        "SELECT (SELECT count(*) FROM (FROM a.{table} EXCEPT ALL FROM b.{table}))
                              + (SELECT count(*) FROM (FROM b.{table} EXCEPT ALL FROM a.{table}))"
                    ),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(diff, 0, "{table} differs after resume");
        }
        let rows: i64 = (0..=20).map(|h| rows_in(h) as i64).sum();
        assert_eq!(count(&split, "SELECT count(*) FROM txs"), rows);
    }

    /// Rows and blocks pushed after the last commit leave no trace when the run dies.
    #[test]
    fn uncommitted_batch_leaves_nothing() {
        let columns = &schema_ref().columns;
        let path = db_path("uncommitted");
        let mut sink = DuckDbSink::create(&path, &range(0, 10), columns).unwrap();
        feed(&mut sink, 10, 0);
        drop(sink);

        assert_eq!(count(&path, "SELECT count(*) FROM txs"), 0);
        assert_eq!(count(&path, "SELECT count(*) FROM blocks"), 0);
        // With nothing committed, resume restarts at the end height.
        let (_, state) = DuckDbSink::open(&path, columns).unwrap();
        assert!(state.lowest_done.is_none());
        assert_eq!(state.range.end_height, 10);
    }

    /// Blocks that write no rows still count as done.
    #[test]
    fn zero_row_blocks_are_done() {
        let columns = &schema_ref().columns;
        let path = db_path("zero_rows");
        let mut sink = DuckDbSink::create(&path, &range(0, 5), columns).unwrap();
        for height in (0..=5).rev() {
            sink.end_block(&BlockOutcome {
                height,
                hash: format!("hash{height}"),
                tx_count: 1,
                ..Default::default()
            })
            .unwrap();
        }
        assert_eq!(Box::new(sink).finish().unwrap(), 0);
        assert_eq!(count(&path, "SELECT count(*) FROM blocks"), 6);
        assert_eq!(count(&path, "SELECT count(*) FROM txs"), 0);
    }

    #[test]
    fn start_refuses_existing_file() {
        let columns = &schema_ref().columns;
        let path = db_path("exists");
        Box::new(DuckDbSink::create(&path, &range(0, 1), columns).unwrap())
            .finish()
            .unwrap();
        let err = DuckDbSink::create(&path, &range(0, 1), columns)
            .err()
            .unwrap();
        assert!(err.contains("already exists"), "{err}");
    }

    fn open_err(path: &Path) -> String {
        DuckDbSink::open(path, &schema_ref().columns).err().unwrap()
    }

    #[test]
    fn resume_refuses_missing_file() {
        assert!(open_err(&db_path("missing")).contains("does not exist"));
    }

    #[test]
    fn resume_refuses_complete_scan() {
        let columns = &schema_ref().columns;
        let path = db_path("complete");
        let mut sink = DuckDbSink::create(&path, &range(0, 5), columns).unwrap();
        feed(&mut sink, 5, 0);
        Box::new(sink).finish().unwrap();
        assert!(open_err(&path).contains("already complete"));
    }

    #[test]
    fn resume_refuses_schema_drift() {
        let columns = &schema_ref().columns;
        let path = db_path("drift");
        drop(DuckDbSink::create(&path, &range(0, 5), columns).unwrap());
        Connection::open(&path)
            .unwrap()
            .execute_batch("ALTER TABLE txs DROP COLUMN fp_version")
            .unwrap();
        assert!(open_err(&path).contains("different feature schema"));
    }

    #[test]
    fn resume_refuses_gap_in_done_blocks() {
        let columns = &schema_ref().columns;
        let path = db_path("gap");
        let mut sink = DuckDbSink::create(&path, &range(0, 10), columns).unwrap();
        feed(&mut sink, 10, 5);
        Box::new(sink).finish().unwrap();
        Connection::open(&path)
            .unwrap()
            .execute_batch("DELETE FROM blocks WHERE height = 7")
            .unwrap();
        assert!(open_err(&path).contains("not one contiguous run"));
    }

    /// A Core wallet send from regtest: v2, RBF, anti-fee-sniping locktime one below the block.
    #[test]
    fn analyze_reads_verbose_tx() {
        let input = r#"{
            "hex": "020000000001013179f471ed8a44cd8e4e6772eccd94767593791937e7414c9472bb69ddfcc4390000000000fdffffff0200e1f5050000000016001443f78f9fb859267d13d5d6f67ed6366dc68debaa3f0e102401000000160014e94f1d40dd05446c22f5613c00d6d4130cba225a0247304402203147d621d5df19579f20345272a923b67b3fa618e5efa1a6f5e3ce27ca1f08d002203dec333a36510528e194bcd857e11dde2f1f59be212f629db19f0dc58a53414301210249cc1ee8c732327d4047f8fd8c6688baef5d3c79083a4f8454b69e866d407db765000000",
            "vin": [{"prevout": {"value": 50.00000000, "scriptPubKey": {"hex": "001443f78f9fb859267d13d5d6f67ed6366dc68debaa"}}}]
        }"#;
        let analyze = |tx: &str| analyze_verbose(&serde_json::from_str(tx).unwrap(), 102);
        let f = analyze(input).unwrap();
        assert_eq!(
            serde_json::to_value(&f).unwrap(),
            serde_json::json!({
                "version": "2", "seq": "rbf", "lock": "height_delta_1", "sighash": "ALL",
                "family": "p2wpkh", "lowr": "true", "data": "none",
                "input_order": "single", "output_order": "true"
            })
        );

        let no_prevout = input.replace(r#"{"prevout": {"value": 50.00000000, "scriptPubKey": {"hex": "001443f78f9fb859267d13d5d6f67ed6366dc68debaa"}}}"#, "{}");
        assert!(analyze(&no_prevout).unwrap_err().contains("no prevout"));
        let extra_vin = input.replace(r#""vin": [{"#, r#""vin": [{}, {"#);
        assert!(analyze(&extra_vin).unwrap_err().contains("2 vin entries"));
    }

    /// bitcoind prints BTC with 8 decimals; values like 0.29 have no exact f64.
    #[test]
    fn btc_values_convert_to_exact_sats() {
        for (btc, sat) in [
            (0.29, 29_000_000),
            (0.00000001, 1),
            (20999999.9769, 2_099_999_997_690_000),
        ] {
            assert_eq!(bitcoin::Amount::from_btc(btc).unwrap().to_sat(), sat);
        }
    }
}
