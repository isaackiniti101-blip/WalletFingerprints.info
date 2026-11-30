mod harness;

use std::process::{Command, Output};

use harness::Regtest;
use serde_json::{Value, json};

/// Run `lookup` with the node's RPC environment, then `env` on top.
fn run(node: &Regtest, args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_Wallet-Fingerprint-Data-Collection"))
        .arg("lookup")
        .args(args)
        .envs(node.rpc_env())
        .envs(env.iter().copied())
        .output()
        .expect("run lookup")
}

/// Run `lookup` as Caddy's CGI does for `path`, returning the response head and JSON body.
fn cgi(node: &Regtest, path: &str, env: &[(&str, &str)]) -> (String, Value) {
    let env = [
        &[("GATEWAY_INTERFACE", "CGI/1.1"), ("PATH_INFO", path)],
        env,
    ]
    .concat();
    let out = run(node, &[], &env);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = String::from_utf8(out.stdout).unwrap();
    let (head, body) = out.split_once("\r\n\r\n").expect("CGI head");
    (
        head.to_string(),
        serde_json::from_str(body).expect("JSON body"),
    )
}

#[test]
fn mempool_and_confirmed_lookups_agree() {
    let node = Regtest::start();
    // A parent paying the wallet twice, and a child spending both while neither is confirmed.
    let utxo = node.fund("bech32");
    let (a, b) = (node.address("bech32"), node.address("bech32m"));
    let parent = node.spend(
        json!([{"txid": utxo.txid, "vout": utxo.vout}]),
        json!([{a.clone(): 0.5}, {b.clone(): 0.4999}]),
        0,
        2,
        "DEFAULT",
    );
    let to = node.address("bech32");
    let child = node.spend(
        json!([
            {"txid": parent, "vout": node.vout_to(&parent, &a)},
            {"txid": parent, "vout": node.vout_to(&parent, &b)},
        ]),
        json!({to: 0.9998}),
        0,
        2,
        "DEFAULT",
    );
    let tip = node.height();

    let (head, mempool) = cgi(&node, &format!("/api/tx/{child}"), &[]);
    assert_eq!(
        head,
        "Status: 200 OK\r\nContent-Type: application/json\r\nCache-Control: no-store"
    );
    assert_eq!(mempool["txid"], child);
    assert_eq!(mempool["confirmed"], false);
    assert_eq!(mempool["block_height"], tip + 1);
    assert_eq!(mempool["block_hash"], Value::Null);

    let block = node.mine_block();
    let (head, confirmed) = cgi(&node, &format!("/api/tx/{}/", child.to_uppercase()), &[]);
    assert!(
        head.ends_with("Cache-Control: public, max-age=86400"),
        "{head}"
    );
    assert_eq!(confirmed["confirmed"], true);
    assert_eq!(confirmed["block_height"], block.height);
    // The prevouts filled in from the parent match the ones bitcoind gives once confirmed.
    assert!(confirmed["fingerprint"]["seq"].is_string());
    assert_eq!(confirmed["fingerprint"], mempool["fingerprint"]);
}

#[test]
fn errors_map_to_http_statuses() {
    let mut node = Regtest::start();
    let coinbase = node.mine_block().txids[0].clone();
    let unknown = "aa".repeat(32);
    let cases = [
        ("/api/tx/xyz", &[][..], "400 Bad Request"),
        (&format!("/api/tx/{unknown}"), &[], "404 Not Found"),
        (
            &format!("/api/tx/{coinbase}"),
            &[],
            "422 Unprocessable Content",
        ),
        (
            &format!("/api/tx/{coinbase}"),
            &[("BITCOIN_RPC_USER", "u"), ("BITCOIN_RPC_PASSWORD", "p")],
            "502 Bad Gateway",
        ),
        (
            &format!("/api/tx/{coinbase}"),
            &[("BITCOIN_RPC_COOKIE", "")],
            "500 Internal Server Error",
        ),
    ];
    for (path, env, status) in cases {
        let (head, body) = cgi(&node, path, env);
        assert!(
            head.starts_with(&format!("Status: {status}\r\n")),
            "{path}: {head}"
        );
        assert!(head.ends_with("Cache-Control: no-store"), "{head}");
        assert!(body["error"].is_string(), "{body}");
    }

    let out = run(&node, &[&unknown], &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("404 transaction not found"));

    // bitcoind deletes its cookie on shutdown.
    node.stop();
    let path = format!("/api/tx/{coinbase}");
    for env in [
        &[][..],
        &[("BITCOIN_RPC_USER", "u"), ("BITCOIN_RPC_PASSWORD", "p")],
    ] {
        let (head, _) = cgi(&node, &path, env);
        assert!(
            head.starts_with("Status: 503 Service Unavailable\r\n"),
            "{head}"
        );
    }
}
