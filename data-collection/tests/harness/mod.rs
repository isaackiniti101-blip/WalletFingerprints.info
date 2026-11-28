//! A regtest bitcoind for integration tests, and the scanner binary to run against it.
//!
//! bitcoind comes from `BITCOIND_EXE` or `PATH`; the flake's dev shell and
//! package checks provide it.

use std::path::PathBuf;
use std::process::{Command, Output};

use corepc_node::{Client, Node};

/// A running regtest node with a funded wallet.
///
/// Its data directory is a temp dir removed on drop.
pub struct Regtest {
    node: Node,
}

impl Regtest {
    /// Start a node and mine 101 blocks, so the first coinbase is spendable.
    pub fn start() -> Self {
        let exe = corepc_node::exe_path().expect("bitcoind not found; set BITCOIND_EXE");
        let node = Node::new(exe).expect("start bitcoind");
        let regtest = Self { node };
        regtest.mine(101);
        regtest
    }

    /// RPC client for the node's wallet.
    pub fn client(&self) -> &Client {
        &self.node.client
    }

    /// Mine `n` blocks to a fresh wallet address.
    pub fn mine(&self, n: usize) {
        let address = self.client().new_address().expect("new address");
        self.client()
            .generate_to_address(n, &address)
            .expect("generate blocks");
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
}

/// Run the scanner binary with `args`.
pub fn scanner(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_Wallet-Fingerprint-Data-Collection"))
        .args(args)
        .output()
        .expect("run scanner")
}
