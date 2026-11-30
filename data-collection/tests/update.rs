//! End-to-end check of `update` against a regtest node.

mod harness;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::{Command, Output};

use harness::Regtest;
use serde_json::{Value, json};

/// Run `update prev out` against the node, authenticating with `auth_file`.
fn update(node: &Regtest, prev: &Path, out: &Path, end: u32, auth_file: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_Wallet-Fingerprint-Data-Collection"))
        .arg("update")
        .arg(prev)
        .arg(out)
        .args(["--rpc-url", &node.rpc_url()])
        .arg("--rpc-auth-file")
        .arg(auth_file)
        .args(["--update-end", &end.to_string()])
        .output()
        .expect("run update")
}

/// Non-coinbase transactions in `from..=to`. Every regtest block starts with its coinbase.
fn non_coinbase_txs(node: &Regtest, from: u32, to: u32) -> u64 {
    (from..=to)
        .map(|height| {
            let block = node.rpc("getblock", &[json!(node.hash(height)), json!(1)]);
            block["tx"].as_array().unwrap().len() as u64 - 1
        })
        .sum()
}

/// Fund one output of each address type, then spend all four together.
///
/// The inputs are the same amount, so value order says nothing, and they are spent in
/// reverse BIP69 order. Both calls therefore get the same input-order fingerprint, and the
/// second update adds to the first instead of only inserting new states.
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

/// Updating in two steps must give the same file as one update over the whole range,
/// and a reorg past the file's end or bad credentials must stop the run.
#[test]
fn update_over_rpc_matches_single_pass() {
    let node = Regtest::start();
    mine_mixed_spend(&node);
    let first_end = node.height();
    mine_mixed_spend(&node);
    mine_parent_and_child(&node);
    let second_end = node.height();

    // Genesis holds only its coinbase, which is never counted.
    let seed = node.db("seed.json");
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
        node.db("first.json"),
        node.db("stepped.json"),
        node.db("whole.json"),
    );
    let cookie = node.cookie();
    assert_ok(&update(&node, &seed, &first, first_end, cookie));
    assert_ok(&update(&node, &first, &stepped, second_end, cookie));
    assert_ok(&update(&node, &seed, &whole, second_end, cookie));

    let whole_json = read_json(&whole);
    let stepped_json = read_json(&stepped);
    assert_eq!(stepped_json, whole_json);
    assert_eq!(whole_json["window"]["end_height"], second_end);
    assert_eq!(whole_json["window"]["end_hash"], node.hash(second_end));
    assert_eq!(
        whole_json["total"].as_u64().unwrap(),
        non_coinbase_txs(&node, 1, second_end),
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
    assert_ok(&update(&node, &whole, &whole, second_end, cookie));
    assert_eq!(read_json(&whole), whole_json);

    let mut ahead_json = whole_json.clone();
    ahead_json["window"]["end_height"] = json!(second_end + 1);
    ahead_json["window"]["blocks"] = json!(ahead_json["window"]["blocks"].as_u64().unwrap() + 1);
    ahead_json["window"]["end_hash"] = json!("hash-from-a-node-ahead-of-this-one");
    let ahead = node.db("ahead.json");
    std::fs::write(&ahead, ahead_json.to_string()).unwrap();
    let ahead_out = node.db("ahead-out.json");
    assert_fails_with(
        &update(&node, &ahead, &ahead_out, second_end, cookie),
        &format!("no block at height {}", second_end + 1),
    );
    assert!(!ahead_out.exists(), "failed update wrote {ahead_out:?}");

    let wrong = node.db("wrong.cookie");
    std::fs::write(&wrong, "__cookie__:wrong").unwrap();
    let rejected = node.db("x.json");
    assert_fails_with(
        &update(&node, &whole, &rejected, second_end, &wrong),
        "rejected the RPC credentials",
    );
    assert!(!rejected.exists(), "failed update wrote {rejected:?}");

    node.rpc("invalidateblock", &[json!(node.hash(second_end))]);
    node.mine(3);
    let reorg_out = node.db("y.json");
    assert_fails_with(
        &update(&node, &whole, &reorg_out, node.height(), cookie),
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
