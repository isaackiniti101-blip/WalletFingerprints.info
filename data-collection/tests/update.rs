//! End-to-end check of `update` against a regtest node.

mod harness;

use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Output};

use harness::Regtest;
use serde_json::{Value, json};

/// Run `update out --depth depth` against the node, authenticating with `cookie`.
fn update(node: &Regtest, out: &Path, depth: u32, cookie: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_Wallet-Fingerprint-Data-Collection"))
        .arg("update")
        .arg(out)
        .envs(node.rpc_env())
        .env("BITCOIN_RPC_COOKIE", cookie)
        .args(["--depth", &depth.to_string()])
        .output()
        .expect("run update")
}

/// Non-coinbase transactions in `from..=to`. Every regtest block starts with its coinbase.
fn non_coinbase_txs(node: &Regtest, from: u32, to: u32) -> u64 {
    (from..=to)
        .map(|height| {
            let block = node.rpc("getblock", &[json!(node.blockhash(height)), json!(1)]);
            block["tx"].as_array().unwrap().len() as u64 - 1
        })
        .sum()
}

/// Fund one output of each address type, then spend all four together.
///
/// The inputs are the same amount, so value order says nothing, and they are spent in
/// reverse BIP69 order, so the fingerprint's input order is `unknown`.
fn mine_mixed_spend(node: &Regtest) {
    let utxos = ["legacy", "p2sh-segwit", "bech32", "bech32m"].map(|kind| node.fund(kind));
    node.mine(1);

    let mut utxos: Vec<(String, u64)> = utxos.into_iter().map(|u| (u.txid, u.vout)).collect();
    // BIP69 orders by txid, then vout. Reversing that is not BIP69, and equal amounts are
    // neither ascending nor descending, so the fingerprint's input order is `unknown`.
    utxos.sort();
    utxos.reverse();
    let inputs: Vec<Value> = utxos
        .iter()
        .map(|(txid, vout)| json!({ "txid": txid, "vout": vout }))
        .collect();
    // 4 BTC in and a 0.0001 BTC fee. Locktime 0 and no RBF keep the sequence and locktime
    // fingerprints identical across the two spends. The amount is a string so Core parses
    // the decimal exactly.
    let destination = node.address("bech32");
    node.spend(
        json!(inputs),
        json!({ destination: "3.9999" }),
        0,
        2,
        "DEFAULT",
    );
    node.mine(1);
}

/// A parent and the child that spends it, confirmed in one block.
fn mine_parent_and_child(node: &Regtest) {
    let parent_address = node.address("bech32");
    let parent = node.send(&parent_address);
    let vout = node.vout_to(&parent, &parent_address);
    let child_address = node.address("bech32");
    let child = node.spend(
        json!([{ "txid": parent, "vout": vout }]),
        json!({ child_address: "0.9999" }),
        0,
        2,
        "DEFAULT",
    );
    let block = node.mine_block();
    assert!(
        block.txids.contains(&parent) && block.txids.contains(&child),
        "parent and child were not confirmed together: {:?}",
        block.txids
    );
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

/// `update` counts exactly the `--depth` blocks ending 5 below the tip, and bad
/// credentials stop the run.
#[test]
fn update_counts_the_blocks_below_the_tip() {
    let node = Regtest::start();
    mine_mixed_spend(&node);
    mine_mixed_spend(&node);
    mine_parent_and_child(&node);
    let last = node.height();
    node.mine(5);
    let cookie = node.cookie();

    // Depth `last` reaches block 1; genesis holds only its coinbase, which is never counted.
    let whole = node.db("whole.json");
    assert_ok(&update(&node, &whole, last, cookie));
    let whole_json = read_json(&whole);
    assert_eq!(
        whole_json["window"],
        json!({ "start_height": 1, "end_height": last, "blocks": last })
    );
    assert_eq!(
        whole_json["total"].as_u64().unwrap(),
        non_coinbase_txs(&node, 1, last),
        "counted transactions do not match the node"
    );
    assert!(
        has_mixed_spend(&whole_json),
        "no fingerprint spends all four address types: {}",
        whole_json["fingerprints"]
    );

    let recent = node.db("recent.json");
    assert_ok(&update(&node, &recent, 2, cookie));
    let recent_json = read_json(&recent);
    assert_eq!(
        recent_json["window"],
        json!({ "start_height": last - 1, "end_height": last, "blocks": 2 })
    );
    assert_eq!(
        recent_json["total"].as_u64().unwrap(),
        non_coinbase_txs(&node, last - 1, last)
    );

    // Rerunning onto an existing file replaces it.
    assert_ok(&update(&node, &whole, last, cookie));
    assert_eq!(read_json(&whole), whole_json);

    let wrong = node.db("wrong.cookie");
    std::fs::write(&wrong, "__cookie__:wrong").unwrap();
    let rejected = node.db("x.json");
    assert_fails_with(&update(&node, &rejected, last, &wrong), "status: 401");
    assert!(!rejected.exists(), "failed update wrote {rejected:?}");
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
            // Sighash values can contain `|`, so count from the right: family is 5th from the end.
            let family = fingerprint["state"]
                .as_str()
                .unwrap()
                .rsplit('|')
                .nth(4)
                .unwrap();
            family.split('+').collect::<HashSet<_>>() == mixed
        })
}
