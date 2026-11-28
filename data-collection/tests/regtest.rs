mod harness;

use harness::{Regtest, query, scan, value};
use serde_json::json;

// The scan process.

#[test]
fn scan_writes_every_block_and_non_coinbase_tx() {
    let mut node = Regtest::start();
    let sends: Vec<String> = (0..3).map(|_| node.send(&node.address("bech32"))).collect();
    let block = node.mine_block();
    node.send(&node.address("bech32"));
    let tip = node.mine_block();
    let conn = node.scan_all();

    assert_eq!(query(&conn, "SELECT start_height FROM scan"), 0);
    assert_eq!(
        query(&conn, "SELECT end_height FROM scan"),
        tip.height as i64
    );
    assert_eq!(
        query(&conn, "SELECT count(*) FROM blocks"),
        tip.height as i64 + 1
    );
    assert_eq!(
        query(
            &conn,
            "SELECT count(*) FROM blocks WHERE \"rows\" != tx_count - 1 OR skipped != 0"
        ),
        0
    );
    assert_eq!(query(&conn, "SELECT count(*) FROM txs"), 4);
    for txid in &sends {
        assert_eq!(
            value(&conn, &block, txid, "block_height"),
            block.height as i64
        );
    }
    assert_eq!(
        query(
            &conn,
            &format!(
                "SELECT count(*) FROM txs WHERE block_height = {} AND tx_index BETWEEN 1 AND 3",
                block.height
            )
        ),
        3
    );
}

#[test]
fn scan_covers_only_the_requested_heights() {
    let mut node = Regtest::start();
    node.send(&node.address("bech32"));
    let tip = node.mine_block();
    let data_dir = node.stop();

    let depth = scan(&data_dir, &node.db("depth.duckdb"), &["--depth", "2"]);
    assert_eq!(
        query(
            &depth,
            "SELECT min(height) * 1000 + max(height) FROM blocks"
        ),
        (tip.height as i64 - 1) * 1000 + tip.height as i64
    );
    assert_eq!(
        query(&depth, "SELECT count(*) FROM txs"),
        tip.txids.len() as i64 - 1
    );

    let range = scan(
        &data_dir,
        &node.db("range.duckdb"),
        &["--start-height", "50", "--end-height", "60"],
    );
    assert_eq!(
        query(&range, "SELECT start_height * 1000 + end_height FROM scan"),
        50_060
    );
    assert_eq!(query(&range, "SELECT count(*) FROM blocks"), 11);
    assert_eq!(
        query(
            &range,
            "SELECT min(height) * 1000 + max(height) FROM blocks"
        ),
        50_060
    );
    // Blocks 50..=60 hold only coinbases.
    assert_eq!(query(&range, "SELECT count(*) FROM txs"), 0);
}

// Txs as Bitcoin Core builds them.

/// One input from `utxo` with `sequence`, if given.
fn input(utxo: &harness::Utxo, sequence: Option<u32>) -> serde_json::Value {
    let mut input = json!({"txid": utxo.txid, "vout": utxo.vout});
    if let Some(sequence) = sequence {
        input["sequence"] = json!(sequence);
    }
    input
}

#[test]
fn sendtoaddress_defaults() {
    let mut node = Regtest::start();
    let txid = node.send(&node.address("bech32m"));
    let block = node.mine_block();
    let conn = node.scan_all();
    let v = |column: &str| value(&conn, &block, &txid, column);

    assert_eq!(v("fp_version"), 2);
    assert_eq!(v("fp_sequence_shape__rbf"), 1);
    // Anti-fee-sniping sets the tip as locktime, or 1 in 10 times up to 99 blocks before it.
    assert_eq!(
        v("h_locktime_shape__height_delta_1")
            + v("h_locktime_shape__height_delta_2_9")
            + v("h_locktime_shape__height_delta_10_99")
            + v("h_locktime_shape__height_delta_100_plus"),
        1
    );
    assert_eq!(v("fp_any_low_r_grinding"), 1);
    assert_eq!(v("h_sighash__ALL"), 1);
    assert_eq!(v("input_type__p2wpkh"), 1);
    assert_eq!(v("fp_input_order__single"), 1);
    assert_eq!(v("fp_output_structure__double"), 1);
    // Change takes the payment's script type.
    assert_eq!(v("output_type__p2tr"), 1);
    assert_eq!(v("output_type__p2wpkh_v0"), 0);
    assert_eq!(v("change_heuristic__script_type_match"), 0);
}

#[test]
fn spends_from_each_address_type() {
    let mut node = Regtest::start();
    let cases = [
        ("legacy", "input_type__p2pkh"),
        ("p2sh-segwit", "input_type__p2sh_p2wpkh"),
        ("bech32", "input_type__p2wpkh"),
        ("bech32m", "input_type__p2tr_keypath"),
    ];
    let utxos: Vec<_> = cases.iter().map(|(t, _)| node.fund(t)).collect();
    node.mine_block();
    let txids: Vec<String> = utxos
        .iter()
        .map(|u| {
            let to = node.address("bech32");
            node.spend(
                json!([input(u, None)]),
                json!({to: 0.9999}),
                0,
                2,
                "DEFAULT",
            )
        })
        .collect();
    let block = node.mine_block();
    let conn = node.scan_all();

    for ((address_type, column), txid) in cases.iter().zip(&txids) {
        let v = |column: &str| value(&conn, &block, txid, column);
        assert_eq!(v(column), 1, "{address_type}");
        if *address_type == "bech32m" {
            assert_eq!(v("h_sighash__DEFAULT"), 1);
            assert_eq!(v("fp_schnorr_sighash_form__default"), 1);
        } else {
            assert_eq!(v("h_sighash__ALL"), 1, "{address_type}");
            assert_eq!(v("fp_any_low_r_grinding"), 1, "{address_type}");
        }
    }
}

#[test]
fn signs_with_the_requested_sighash() {
    let mut node = Regtest::start();
    let cases = [
        ("bech32", "ALL|ANYONECANPAY", "h_sighash__ALL|ANYONECANPAY"),
        ("bech32", "NONE", "h_sighash__NONE"),
        ("bech32", "SINGLE", "h_sighash__SINGLE"),
        ("bech32m", "ALL", "fp_schnorr_sighash_form__explicit_all"),
    ];
    let utxos: Vec<_> = cases.iter().map(|(t, _, _)| node.fund(t)).collect();
    node.mine_block();
    let txids: Vec<String> = utxos
        .iter()
        .zip(&cases)
        .map(|(u, (_, sighash, _))| {
            let to = node.address("bech32");
            node.spend(json!([input(u, None)]), json!({to: 0.9999}), 0, 2, sighash)
        })
        .collect();
    let block = node.mine_block();
    let conn = node.scan_all();

    for ((_, sighash, column), txid) in cases.iter().zip(&txids) {
        assert_eq!(value(&conn, &block, txid, column), 1, "{sighash}");
    }
}

#[test]
fn keeps_the_given_version_sequence_and_locktime() {
    let mut node = Regtest::start();
    let utxos: Vec<_> = (0..4).map(|_| node.fund("bech32")).collect();
    node.mine_block();
    let tip = node.height();
    // (version, sequence, locktime, expected columns)
    let cases = [
        (
            1,
            0xffff_ffff,
            0,
            ["fp_sequence_shape__final", "h_locktime_shape__none"],
        ),
        (
            3,
            0xffff_fffe,
            tip,
            [
                "fp_sequence_shape__locktime_no_rbf",
                "h_locktime_shape__height_delta_1",
            ],
        ),
        (
            2,
            1,
            0,
            [
                "fp_sequence_shape__relative_blocks",
                "h_locktime_shape__none",
            ],
        ),
        (
            2,
            0xffff_fffe,
            500_000_001,
            [
                "fp_sequence_shape__locktime_no_rbf",
                "h_locktime_shape__timestamp",
            ],
        ),
    ];
    let txids: Vec<String> = utxos
        .iter()
        .zip(&cases)
        .map(|(u, (version, sequence, locktime, _))| {
            let to = node.address("bech32");
            node.spend(
                json!([input(u, Some(*sequence))]),
                json!({to: 0.9999}),
                *locktime,
                *version,
                "DEFAULT",
            )
        })
        .collect();
    let block = node.mine_block();
    let conn = node.scan_all();

    for ((version, sequence, locktime, columns), txid) in cases.iter().zip(&txids) {
        let case = format!("version {version} sequence {sequence:#x} locktime {locktime}");
        assert_eq!(
            value(&conn, &block, txid, "fp_version"),
            *version as i64,
            "{case}"
        );
        for column in columns {
            assert_eq!(value(&conn, &block, txid, column), 1, "{case}: {column}");
        }
    }
}

#[test]
fn keeps_the_given_input_and_output_order() {
    let mut node = Regtest::start();
    let mut utxos: Vec<_> = (0..4).map(|_| node.fund("bech32")).collect();
    node.mine_block();
    // BIP69 orders inputs by prev txid as displayed, then vout.
    utxos.sort_by(|a, b| (&a.txid, a.vout).cmp(&(&b.txid, b.vout)));
    let (low, high) = (node.address("bech32"), node.address("bech32"));

    let sorted = node.spend(
        json!([input(&utxos[0], None), input(&utxos[1], None)]),
        json!([{low.clone(): 0.5}, {high.clone(): 1.4999}]),
        0,
        2,
        "DEFAULT",
    );
    let unsorted = node.spend(
        json!([input(&utxos[3], None), input(&utxos[2], None)]),
        json!([{high: 1.4999}, {low: 0.5}]),
        0,
        2,
        "DEFAULT",
    );
    let block = node.mine_block();
    let conn = node.scan_all();

    assert_eq!(value(&conn, &block, &sorted, "fp_input_order__bip69"), 1);
    assert_eq!(value(&conn, &block, &sorted, "fp_outputs_bip69_sorted"), 1);
    assert_eq!(value(&conn, &block, &unsorted, "fp_input_order__bip69"), 0);
    assert_eq!(
        value(&conn, &block, &unsorted, "fp_outputs_bip69_sorted"),
        0
    );
}

#[test]
fn op_return_output() {
    let mut node = Regtest::start();
    let utxo = node.fund("bech32");
    node.mine_block();
    let to = node.address("bech32");
    let txid = node.spend(
        json!([input(&utxo, None)]),
        json!([{to: 0.9999}, {"data": "deadbeef"}]),
        0,
        2,
        "DEFAULT",
    );
    let block = node.mine_block();
    let conn = node.scan_all();

    assert_eq!(value(&conn, &block, &txid, "output_type__op_return"), 1);
}

#[test]
fn child_spending_a_parent_in_the_same_block() {
    let mut node = Regtest::start();
    let address = node.address("bech32");
    let parent = node.send(&address);
    let utxo = harness::Utxo {
        vout: node.vout_to(&parent, &address),
        txid: parent.clone(),
    };
    let to = node.address("bech32");
    let child = node.spend(
        json!([input(&utxo, None)]),
        json!({to: 0.9999}),
        0,
        2,
        "DEFAULT",
    );
    let block = node.mine_block();
    let conn = node.scan_all();

    assert_eq!(value(&conn, &block, &parent, "h_cpfp__parent"), 1);
    assert_eq!(value(&conn, &block, &child, "h_cpfp__child"), 1);
}
