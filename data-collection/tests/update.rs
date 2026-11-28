//! End-to-end check of `update` against a throwaway regtest node.
//!
//! Starts its own `bitcoind`, so it is ignored by default. Run it with
//! `BITCOIND=/path/to/bitcoind cargo test --test update -- --ignored`.

use std::collections::{HashMap, HashSet};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_Wallet-Fingerprint-Data-Collection");

/// A regtest `bitcoind` in its own temp dir, stopped and deleted on drop.
struct Node {
    child: Child,
    dir: PathBuf,
    url: String,
}

impl Node {
    fn start() -> Node {
        let bitcoind = std::env::var("BITCOIND").expect("set BITCOIND to a bitcoind binary");
        let dir = tempfile::Builder::new()
            .prefix("kp_regtest_")
            .tempdir()
            .unwrap()
            .keep();
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let child = Command::new(bitcoind)
            .arg("-regtest")
            .arg(format!("-datadir={}", dir.display()))
            .arg(format!("-rpcport={port}"))
            .args(["-listen=0", "-fallbackfee=0.0002"])
            .stdout(Stdio::null())
            .spawn()
            .expect("start bitcoind");
        let node = Node {
            child,
            dir,
            url: format!("http://127.0.0.1:{port}"),
        };
        node.wait_ready();
        node
    }

    fn cookie(&self) -> PathBuf {
        self.dir.join("regtest/.cookie")
    }

    fn wait_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            if self.cookie().exists() && self.try_rpc("getblockchaininfo", json!([])).is_ok() {
                return;
            }
            thread::sleep(Duration::from_millis(200));
        }
        panic!("bitcoind in {} did not come up", self.dir.display());
    }

    fn try_rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        let auth = std::fs::read_to_string(self.cookie()).map_err(|e| e.to_string())?;
        let body = json!({ "jsonrpc": "1.0", "id": 0, "method": method, "params": params });
        let agent = ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .http_status_as_error(false)
                .timeout_global(Some(Duration::from_secs(10)))
                .build(),
        );
        let mut res = agent
            .post(&self.url)
            .header(
                "Authorization",
                format!("Basic {}", BASE64.encode(auth.trim())),
            )
            .send(body.to_string())
            .map_err(|e| e.to_string())?;
        let reply: Value =
            serde_json::from_reader(res.body_mut().as_reader()).map_err(|e| e.to_string())?;
        match &reply["error"] {
            Value::Null => Ok(reply["result"].clone()),
            err => Err(err.to_string()),
        }
    }

    fn rpc(&self, method: &str, params: Value) -> Value {
        self.try_rpc(method, params)
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    fn mine(&self, blocks: u32, address: &str) {
        self.rpc("generatetoaddress", json!([blocks, address]));
    }

    fn height(&self) -> u64 {
        self.rpc("getblockcount", json!([])).as_u64().unwrap()
    }

    fn hash(&self, height: u64) -> String {
        self.rpc("getblockhash", json!([height]))
            .as_str()
            .unwrap()
            .to_string()
    }

    fn address(&self, kind: &str) -> String {
        self.rpc("getnewaddress", json!(["", kind]))
            .as_str()
            .unwrap()
            .to_string()
    }

    /// Non-coinbase transactions in `from..=to`. Every regtest block starts with its coinbase.
    fn non_coinbase_txs(&self, from: u64, to: u64) -> u64 {
        (from..=to)
            .map(|height| {
                let block = self.rpc("getblock", json!([self.hash(height), 1]));
                block["tx"].as_array().unwrap().len() as u64 - 1
            })
            .sum()
    }

    /// Fund one output of each address type, then spend all four together.
    ///
    /// The inputs are the same amount, so value order says nothing, and they are spent in
    /// reverse BIP69 order. Both calls therefore get the same input-order fingerprint, and the
    /// second update adds to the first instead of only inserting new states.
    fn mine_mixed_spend(&self, miner: &str) {
        let mut outputs = serde_json::Map::new();
        let mut addresses = Vec::new();
        for kind in ["legacy", "p2sh-segwit", "bech32", "bech32m"] {
            let address = self.address(kind);
            outputs.insert(address.clone(), json!(1));
            addresses.push(address);
        }
        self.rpc("sendmany", json!(["", outputs]));
        self.mine(1, miner);

        let mut utxos: Vec<(String, u64)> = self
            .rpc("listunspent", json!([1, 9_999_999, addresses]))
            .as_array()
            .unwrap()
            .iter()
            .map(|utxo| {
                (
                    utxo["txid"].as_str().unwrap().to_string(),
                    utxo["vout"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(utxos.len(), 4, "expected one utxo of each address type");
        // BIP69 orders by txid, then vout. Reversing that is not BIP69, and equal amounts are
        // neither ascending nor descending, so the fingerprint's input order is `unknown`.
        utxos.sort();
        utxos.reverse();

        let inputs: Vec<Value> = utxos
            .iter()
            .map(|(txid, vout)| json!({ "txid": txid, "vout": vout }))
            .collect();
        let destination = self.address("bech32");
        // 4 BTC in and a 0.0001 BTC fee. Locktime 0 and replaceable false keep the sequence and
        // locktime fingerprints identical across the two spends. The amount is a string so Core
        // parses the decimal exactly.
        let raw = self.rpc(
            "createrawtransaction",
            json!([inputs, { destination: "3.9999" }, 0, false]),
        );
        let signed = self.rpc(
            "signrawtransactionwithwallet",
            json!([raw.as_str().unwrap()]),
        );
        assert!(
            signed["complete"].as_bool().unwrap(),
            "mixed spend did not sign: {signed}"
        );
        self.rpc(
            "sendrawtransaction",
            json!([signed["hex"].as_str().unwrap()]),
        );
        self.mine(1, miner);
    }

    /// A parent and the child that spends it, confirmed in one block.
    fn mine_parent_and_child(&self, miner: &str) {
        let parent_address = self.address("bech32");
        let parent = self
            .rpc("sendtoaddress", json!([parent_address, 2]))
            .as_str()
            .unwrap()
            .to_string();
        let details = self.rpc("gettransaction", json!([&parent]));
        let vout = details["details"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|detail| {
                (detail["address"].as_str() == Some(parent_address.as_str()))
                    .then(|| detail["vout"].as_u64().unwrap())
            })
            .expect("parent output");
        let child_address = self.address("bech32");
        let raw = self.rpc(
            "createrawtransaction",
            json!([[{ "txid": parent, "vout": vout }], { child_address: "1.9999" }, 0, false]),
        );
        let signed = self.rpc(
            "signrawtransactionwithwallet",
            json!([raw.as_str().unwrap()]),
        );
        assert!(
            signed["complete"].as_bool().unwrap(),
            "child did not sign: {signed}"
        );
        let child = self
            .rpc(
                "sendrawtransaction",
                json!([signed["hex"].as_str().unwrap()]),
            )
            .as_str()
            .unwrap()
            .to_string();
        self.mine(1, miner);

        let block = self.rpc("getblock", json!([self.hash(self.height()), 1]));
        let txids: Vec<&str> = block["tx"]
            .as_array()
            .unwrap()
            .iter()
            .map(|txid| txid.as_str().unwrap())
            .collect();
        assert!(
            txids.contains(&parent.as_str()) && txids.contains(&child.as_str()),
            "parent and child were not confirmed together: {txids:?}"
        );
    }

    fn update(&self, prev: &Path, out: &Path, end: u64, auth_file: &Path) -> Output {
        Command::new(BIN)
            .arg("update")
            .arg(prev)
            .arg(out)
            .args(["--rpc-url", &self.url])
            .arg("--rpc-auth-file")
            .arg(auth_file)
            .args(["--update-end", &end.to_string()])
            .output()
            .expect("run update")
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.try_rpc("stop", json!([]));
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            thread::sleep(Duration::from_millis(200));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn assert_ok(output: &Output) {
    assert!(
        output.status.success(),
        "update failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_fails_with(output: &Output, message: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "update should have failed");
    assert!(
        stderr.contains(message),
        "expected {message:?} in:\n{stderr}"
    );
}

/// Updating in two steps must give the same file as one update over the whole range,
/// and a reorg past the file's end or bad credentials must stop the run.
#[test]
#[ignore = "starts bitcoind; set BITCOIND and pass --ignored"]
fn update_over_rpc_matches_single_pass() {
    let node = Node::start();
    let work = node.dir.join("work");
    std::fs::create_dir_all(&work).unwrap();

    node.rpc("createwallet", json!(["w"]));
    let miner = node.rpc("getnewaddress", json!(["", "bech32"]));
    let miner = miner.as_str().unwrap();
    // 100 confirmations before a coinbase can be spent, plus the block that mines it.
    node.mine(101, miner);
    node.mine_mixed_spend(miner);
    let first_end = node.height();
    node.mine_mixed_spend(miner);
    node.mine_parent_and_child(miner);
    let second_end = node.height();

    // Genesis holds only its coinbase, which is never counted.
    let seed = work.join("seed.json");
    std::fs::write(
        &seed,
        json!({
            "window": { "start_height": 0, "end_height": 0, "blocks": 1, "end_hash": node.hash(0) },
            "total": 0,
            "fingerprints": []
        })
        .to_string(),
    )
    .unwrap();

    let (first, stepped, whole) = (
        work.join("first.json"),
        work.join("stepped.json"),
        work.join("whole.json"),
    );
    let cookie = node.cookie();
    assert_ok(&node.update(&seed, &first, first_end, &cookie));
    assert_ok(&node.update(&first, &stepped, second_end, &cookie));
    assert_ok(&node.update(&seed, &whole, second_end, &cookie));

    let whole_json = read_json(&whole);
    let stepped_json = read_json(&stepped);
    assert_eq!(stepped_json, whole_json);
    assert_eq!(whole_json["window"]["end_height"], second_end);
    assert_eq!(whole_json["window"]["end_hash"], node.hash(second_end));
    assert_eq!(
        whole_json["total"].as_u64().unwrap(),
        node.non_coinbase_txs(1, second_end),
        "counted transactions do not match the node"
    );
    assert!(
        has_mixed_spend(&whole_json),
        "no fingerprint spends all four address types: {}",
        whole_json["fingerprints"]
    );
    assert!(
        shares_a_grown_fingerprint(&read_json(&first), &stepped_json),
        "second update did not add to a fingerprint from the first\nfirst={}\nstepped={}",
        read_json(&first)["fingerprints"],
        stepped_json["fingerprints"]
    );

    // Same path for the file and the output: the case the atomic replace is for.
    assert_ok(&node.update(&whole, &whole, second_end, &cookie));
    assert_eq!(read_json(&whole), whole_json);

    let mut ahead_json = whole_json.clone();
    ahead_json["window"]["end_height"] = json!(second_end + 1);
    ahead_json["window"]["blocks"] = json!(ahead_json["window"]["blocks"].as_u64().unwrap() + 1);
    ahead_json["window"]["end_hash"] = json!("hash-from-a-node-ahead-of-this-one");
    let ahead = work.join("ahead.json");
    std::fs::write(&ahead, ahead_json.to_string()).unwrap();
    let ahead_out = work.join("ahead-out.json");
    assert_fails_with(
        &node.update(&ahead, &ahead_out, second_end, &cookie),
        &format!("no block at height {}", second_end + 1),
    );
    assert!(!ahead_out.exists(), "failed update wrote {ahead_out:?}");

    let wrong = work.join("wrong.cookie");
    std::fs::write(&wrong, "__cookie__:wrong").unwrap();
    let rejected = work.join("x.json");
    assert_fails_with(
        &node.update(&whole, &rejected, second_end, &wrong),
        "rejected the RPC credentials",
    );
    assert!(!rejected.exists(), "failed update wrote {rejected:?}");

    node.rpc("invalidateblock", json!([node.hash(second_end)]));
    let reorg_miner = node.rpc("getnewaddress", json!(["", "bech32"]));
    node.mine(3, reorg_miner.as_str().unwrap());
    let reorg_out = work.join("y.json");
    assert_fails_with(
        &node.update(&whole, &reorg_out, node.height(), &cookie),
        "reorganized past the file's end",
    );
    assert!(!reorg_out.exists(), "failed update wrote {reorg_out:?}");
}

/// The mixed spend's four input types, joined as the fingerprint's family field.
fn has_mixed_spend(doc: &Value) -> bool {
    let mixed: HashSet<&str> = ["p2pkh", "p2sh_p2wpkh", "p2wpkh", "p2tr_keypath"]
        .into_iter()
        .collect();
    doc["fingerprints"]
        .as_array()
        .unwrap()
        .iter()
        .any(|fingerprint| {
            let family = fingerprint["state"]
                .as_str()
                .unwrap()
                .split('|')
                .nth(4)
                .unwrap();
            family.split('+').collect::<HashSet<_>>() == mixed
        })
}

fn shares_a_grown_fingerprint(first: &Value, stepped: &Value) -> bool {
    let grown = counts(stepped);
    counts(first)
        .into_iter()
        .any(|(state, n)| grown.get(state).copied().unwrap_or(0) > n)
}

fn counts(doc: &Value) -> HashMap<&str, u64> {
    doc["fingerprints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|fingerprint| {
            (
                fingerprint["state"].as_str().unwrap(),
                fingerprint["n"].as_u64().unwrap(),
            )
        })
        .collect()
}
