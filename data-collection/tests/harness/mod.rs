//! A regtest bitcoind for integration tests, and the scanner binary to run against it.
//!
//! bitcoind comes from `BITCOIND_EXE` or `PATH`; the flake's dev shell and
//! package checks provide it.

// Each test crate uses part of the harness.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

use corepc_node::{Client, Conf, Node};
use duckdb::Connection;
use serde_json::{Value, json};

/// A running regtest node with a funded wallet.
///
/// Its data directory is a temp dir removed on drop.
pub struct Regtest {
    node: Node,
}

/// A mined block: its height and txids in block order, coinbase first.
pub struct Block {
    pub height: i32,
    pub txids: Vec<String>,
}

impl Block {
    /// Position of `txid` in the block, the scan's `tx_index`.
    pub fn index(&self, txid: &str) -> i32 {
        self.txids
            .iter()
            .position(|t| t == txid)
            .unwrap_or_else(|| panic!("{txid} not in block {}", self.height)) as i32
    }
}

/// An unspent output of the node's wallet.
pub struct Utxo {
    pub txid: String,
    pub vout: u64,
}

impl Regtest {
    /// Start a node with `-txindex` and mine 101 blocks, so the first coinbase is spendable.
    pub fn start() -> Self {
        let exe = corepc_node::exe_path().expect("bitcoind not found; set BITCOIND_EXE");
        let mut conf = Conf::default();
        conf.args.push("-txindex");
        let node = Node::with_conf(exe, &conf).expect("start bitcoind");
        let regtest = Self { node };
        regtest.mine(101);
        regtest
    }

    /// Environment that points `lookup` at the node's RPC.
    pub fn rpc_env(&self) -> Vec<(&'static str, String)> {
        vec![
            ("BITCOIN_RPC_URL", self.rpc_url()),
            ("BITCOIN_RPC_COOKIE", self.cookie().display().to_string()),
        ]
    }

    /// The node's RPC endpoint.
    pub fn rpc_url(&self) -> String {
        format!("http://{}", self.node.params.rpc_socket)
    }

    /// The node's `.cookie` file.
    pub fn cookie(&self) -> &Path {
        &self.node.params.cookie_file
    }

    /// Hash of the block at `height`.
    pub fn blockhash(&self, height: u32) -> String {
        self.rpc("getblockhash", &[json!(height)])
            .as_str()
            .unwrap()
            .to_string()
    }

    /// RPC client for the node's wallet.
    pub fn client(&self) -> &Client {
        &self.node.client
    }

    /// Call wallet RPC `method`, panicking on an RPC error.
    pub fn rpc(&self, method: &str, args: &[Value]) -> Value {
        self.client()
            .call(method, args)
            .unwrap_or_else(|e| panic!("{method} {args:?}: {e}"))
    }

    /// Mine `n` blocks to a fresh wallet address.
    pub fn mine(&self, n: usize) {
        let address = self.client().new_address().expect("new address");
        self.client()
            .generate_to_address(n, &address)
            .expect("generate blocks");
    }

    /// Mine one block with the mempool's txs.
    pub fn mine_block(&self) -> Block {
        let address = self.address("bech32");
        let hashes = self.rpc("generatetoaddress", &[json!(1), json!(address)]);
        let block = self.rpc("getblock", &[hashes[0].clone(), json!(1)]);
        Block {
            height: block["height"].as_i64().unwrap() as i32,
            txids: block["tx"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t.as_str().unwrap().to_string())
                .collect(),
        }
    }

    /// Chain tip height.
    pub fn height(&self) -> u32 {
        self.rpc("getblockcount", &[]).as_u64().unwrap() as u32
    }

    /// New wallet address of bitcoind's `address_type`, e.g. `legacy` or `bech32m`.
    pub fn address(&self, address_type: &str) -> String {
        self.rpc("getnewaddress", &[json!(""), json!(address_type)])
            .as_str()
            .unwrap()
            .to_string()
    }

    /// Send 1 BTC to a new `address_type` address, unconfirmed until the next block.
    ///
    /// The output is locked so the wallet's own sends leave it for [`Self::spend`].
    pub fn fund(&self, address_type: &str) -> Utxo {
        let address = self.address(address_type);
        let txid = self.send(&address);
        let vout = self.vout_to(&txid, &address);
        self.rpc(
            "lockunspent",
            &[json!(false), json!([{"txid": txid, "vout": vout}])],
        );
        Utxo { txid, vout }
    }

    /// `sendtoaddress` 1 BTC with the wallet's defaults.
    pub fn send(&self, address: &str) -> String {
        self.rpc("sendtoaddress", &[json!(address), json!(1)])
            .as_str()
            .unwrap()
            .to_string()
    }

    /// Index of `txid`'s output paying `address`. `txid` must be in the mempool.
    pub fn vout_to(&self, txid: &str, address: &str) -> u64 {
        let tx = self.rpc("getrawtransaction", &[json!(txid), json!(true)]);
        tx["vout"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["scriptPubKey"]["address"] == address)
            .unwrap_or_else(|| panic!("{txid} pays nothing to {address}"))["n"]
            .as_u64()
            .unwrap()
    }

    /// Build a tx with `createrawtransaction`, sign it with the wallet using
    /// `sighash`, and broadcast it.
    ///
    /// `inputs` and `outputs` take `createrawtransaction`'s JSON forms.
    pub fn spend(
        &self,
        inputs: Value,
        outputs: Value,
        locktime: u32,
        version: u32,
        sighash: &str,
    ) -> String {
        let raw = self.rpc(
            "createrawtransaction",
            &[
                inputs,
                outputs,
                json!(locktime),
                json!(false),
                json!(version),
            ],
        );
        let signed = self.rpc(
            "signrawtransactionwithwallet",
            &[raw, json!([]), json!(sighash)],
        );
        assert_eq!(signed["complete"], true, "{signed}");
        self.rpc("sendrawtransaction", &[signed["hex"].clone()])
            .as_str()
            .unwrap()
            .to_string()
    }

    /// Stop bitcoind, which holds the data directory's lock, and return the
    /// directory for the scanner.
    pub fn stop(&mut self) -> PathBuf {
        self.node.stop().expect("stop bitcoind");
        self.node.workdir().join("regtest")
    }

    /// Path for a scan file inside the node's temp dir.
    pub fn db(&self, name: &str) -> PathBuf {
        self.node.workdir().join(name)
    }

    /// Stop the node and scan its whole chain.
    pub fn scan_all(&mut self) -> Connection {
        let db = self.db("all.duckdb");
        scan(&self.stop(), &db, &[])
    }
}

/// Run `start data_dir db args`, panicking unless it succeeds, and open the scan.
pub fn scan(data_dir: &Path, db: &Path, args: &[&str]) -> Connection {
    let out = Command::new(env!("CARGO_BIN_EXE_Wallet-Fingerprint-Data-Collection"))
        .arg("start")
        .arg(data_dir)
        .arg(db)
        .args(args)
        .output()
        .expect("run scanner");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Connection::open(db).expect("open scan")
}

/// First column of the single row `sql` returns.
pub fn query(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0))
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

/// `column` of `txid`'s row in the scan, with booleans as 0 or 1.
pub fn value(conn: &Connection, block: &Block, txid: &str, column: &str) -> i64 {
    query(
        conn,
        &format!(
            "SELECT CAST(\"{column}\" AS BIGINT) FROM txs WHERE block_height = {} AND tx_index = {}",
            block.height,
            block.index(txid)
        ),
    )
}
