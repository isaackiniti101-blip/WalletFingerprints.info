# Data collection mechanism

Scans a Bitcoin Core data directory via libbitcoinkernel and writes per-tx wallet
fingerprints to a DuckDB file, one scan per file.

```bash
# scan the last 1000 blocks from the tip down
cargo run --release -- start ~/.bitcoin scan.duckdb --chain mainnet --depth 1000

# omit --depth to scan to genesis

# or scan an explicit, inclusive height range
cargo run --release -- start ~/.bitcoin scan.duckdb --chain mainnet --start-height 0 --end-height 49999

# a run that died picks up after its last commit
cargo run --release -- resume ~/.bitcoin scan.duckdb
```

`scan-chunks.sh` splits a range into one file per 50,000 blocks (by default), named
`scan-<chain>-<start>-<end>.duckdb` with both heights inclusive, and appends the
wall time of each run to `scan-timings.tsv` next to them. Rerun it with the same
arguments after a failure to skip finished chunks and resume the interrupted one:

```bash
cargo build --release
./scan-chunks.sh ~/.bitcoin data 0 199999
```

`start` fixes the scan's chain and height range in the file and refuses a file
that already exists. `resume` reads them back, so it takes only the data directory
and the file. It refuses a scan that is already complete, a file written with a
different feature schema, and a data directory whose block at the resume point
has a different hash than the one recorded.

Rows are committed in batches of whole blocks, together with a `blocks` row per
block, so a killed run loses at most the work since its last commit (about
122,880 rows or 60 seconds).

## Updating fingerprints.json

```bash
# add blocks after the file's window, up to height 870000
cargo run --release -- update fingerprints.json new.json --rpc-auth-file ~/.bitcoin/.cookie --update-end 870000

# omit --update-end to stop at tip - 5
# --rpc-url defaults to http://127.0.0.1:8332
```

`--rpc-auth-file` is the node's cookie or, where the job cannot read the node's
data directory, a file holding `user:password` for an `rpcauth` user. Credentials
are only read from a file so they never show in `ps` or shell history. `update`
only needs three read-only calls, so restrict that user:

```
rpcauth=fingerprints:<salt>$<hash>
rpcwhitelist=fingerprints:getblockchaininfo,getblockhash,getblock
```

Each RPC call times out after `--rpc-timeout` seconds (default 120).

`update` reads blocks over RPC from a running node, with `getblock` at verbosity 3,
so the node must keep the undo data for the new blocks (Bitcoin Core 23 or later).
It reads `window.end_height` from the existing file and scans from the next
block up to `--update-end` into `<output>.scan.duckdb`. That file is cleared
before the scan, so a killed run never blocks the next one, and deleted after.
It aggregates those blocks with `etl/fingerprints.sql`, adds the counts to the
file's per-fingerprint counts, re-ranks the ids, and extends the window. The
result is written to the output path, overwriting it. With no new blocks it
writes the file unchanged and succeeds.

Stopping 5 blocks below the tip keeps reorgs out of the file in practice. As a
backstop, the file records `window.end_hash`, and `update` refuses to run if the
node's block at `end_height` has a different hash, since the counts cannot be
unwound and the file has to be rebuilt. Files written before `end_hash` existed
get a warning instead. Each fetched block must build on the previous one, so a
reorg during the scan fails the run. Nothing checks that the node is on the same
network as the existing file. The output is written to a unique temporary file
beside the output and renamed into place, so updating a file in place will not
leave a partial write.

## Tables

- `scan`: chain, start and end height, DuckDB version, start time.
- `blocks`: one row per done block with its hash, tx count (coinbase included),
  rows written and txs skipped.
- `txs`: `block_height`, `tx_index` (position in the block), then one column per
  feature. Coinbase txs are not written.

Rows are stored in walk order, so filtering on a `block_height` range reads only
that range:

```sql
SELECT * FROM txs WHERE block_height BETWEEN 800000 AND 809999;
```

`cargo run -- schema` prints the feature column schema on its own.

The `duckdb` crate is pinned to an exact version because a crashed run's WAL must
be replayed by the DuckDB version that wrote it.

## Txid lookup

`lookup` prints one tx's fingerprint facets, confirmed or in the mempool, from
bitcoind's RPC (`txindex=1`). Caddy runs it as a CGI script for `/api/tx/<txid>`.

```bash
BITCOIN_RPC_URL=http://127.0.0.1:18443 BITCOIN_RPC_COOKIE=~/.bitcoin/regtest/.cookie \
  cargo run --release -- lookup <txid>
```

`BITCOIN_RPC_URL` defaults to `http://127.0.0.1:8332`. `BITCOIN_RPC_USER` and
`BITCOIN_RPC_PASSWORD`, when both set, replace the cookie.
