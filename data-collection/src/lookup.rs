//! A txid's fingerprint facets from bitcoind's RPC, confirmed or in the mempool.
//!
//! Runs once per call, from the CLI or as a CGI script. Environment:
//! - `BITCOIN_RPC_URL`: bitcoind RPC endpoint, default `http://127.0.0.1:8332`.
//! - `BITCOIN_RPC_USER` and `BITCOIN_RPC_PASSWORD`: used when both are set.
//! - `BITCOIN_RPC_COOKIE`: bitcoind's `.cookie` file, read on every call otherwise.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::time::Duration;

use jsonrpc::Client;
use jsonrpc::http::bitreq_http::{self, BitreqHttpTransport};
use serde::de::DeserializeOwned;
use serde_json::value::{RawValue, to_raw_value};
use serde_json::{Value, json};

use crate::analyze_verbose;

const RPC_NOT_FOUND: i32 = -5;

/// A lookup that ends in an HTTP error.
///
/// `message` goes to the client. `detail`, if any, goes only to stderr, which
/// Caddy logs.
#[derive(Debug)]
pub struct Failure {
    pub status: u16,
    pub message: &'static str,
    pub detail: Option<String>,
}

fn failure(status: u16, message: &'static str, detail: impl Into<Option<String>>) -> Failure {
    Failure {
        status,
        message,
        detail: detail.into(),
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{} {}", self.status, self.message)?;
        match &self.detail {
            Some(detail) => write!(f, " ({detail})"),
            None => Ok(()),
        }
    }
}

/// For callers that report errors as text, such as `update`.
impl From<Failure> for String {
    fn from(f: Failure) -> String {
        f.to_string()
    }
}

/// A non-empty environment variable.
fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

pub(crate) fn client(timeout: Duration) -> Result<Client, Failure> {
    let url = env("BITCOIN_RPC_URL").unwrap_or("http://127.0.0.1:8332".into());
    let builder = BitreqHttpTransport::builder()
        .url(&url)
        .map_err(|e| failure(500, "lookup misconfigured", format!("{url}: {e}")))?
        .timeout(timeout);
    let builder = match (
        env("BITCOIN_RPC_USER"),
        env("BITCOIN_RPC_PASSWORD"),
        env("BITCOIN_RPC_COOKIE"),
    ) {
        (Some(user), Some(password), _) => builder.basic_auth(user, Some(password)),
        (_, _, Some(cookie)) => {
            // bitcoind deletes its cookie on shutdown, e.g. while a scan has the datadir.
            let creds = std::fs::read_to_string(&cookie).map_err(|e| {
                failure(
                    503,
                    "lookup unavailable",
                    format!("read cookie {cookie}: {e}"),
                )
            })?;
            builder.cookie_auth(creds.trim())
        }
        _ => {
            return Err(failure(
                500,
                "lookup misconfigured",
                "no RPC credentials configured".to_string(),
            ));
        }
    };
    Ok(Client::with_transport(builder.build()))
}

fn rpc_failure(method: &str, e: jsonrpc::Error) -> Failure {
    let unreachable = matches!(
        &e,
        jsonrpc::Error::Transport(t)
            if matches!(t.downcast_ref::<bitreq_http::Error>(), Some(bitreq_http::Error::Bitreq(_)))
    );
    if unreachable {
        failure(
            503,
            "lookup unavailable",
            format!("bitcoind unreachable: {e}"),
        )
    } else {
        failure(502, "bitcoind error", format!("{method}: {e}"))
    }
}

fn raw(params: Value) -> Box<RawValue> {
    to_raw_value(&params).expect("JSON values serialize")
}

/// Call RPC `method` and decode its result as `T`.
pub(crate) fn call<T: DeserializeOwned>(
    client: &Client,
    method: &str,
    params: Value,
) -> Result<T, Failure> {
    client
        .call(method, Some(&raw(params)))
        .map_err(|e| rpc_failure(method, e))
}

/// Facets of `txid`, confirmed or in the mempool, with where the tx stands.
pub fn lookup(txid: &str) -> Result<Value, Failure> {
    if !(txid.len() == 64 && txid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))) {
        return Err(failure(400, "txid must be 64 hex characters", None));
    }
    let client = client(Duration::from_secs(10))?;
    let mut tx = match client.call::<Value>("getrawtransaction", Some(&raw(json!([txid, 2])))) {
        Err(jsonrpc::Error::Rpc(e)) if e.code == RPC_NOT_FOUND => {
            return Err(failure(404, "transaction not found", None));
        }
        reply => reply.map_err(|e| rpc_failure("getrawtransaction", e))?,
    };
    if tx["vin"][0].get("coinbase").is_some() {
        return Err(failure(
            422,
            "coinbase transactions have no fingerprint",
            None,
        ));
    }

    let block_hash = tx.get("blockhash").cloned();
    let block_height = match &block_hash {
        Some(hash) => call::<Value>(&client, "getblockheader", json!([hash]))?["height"].as_i64(),
        None => {
            let tip: i64 = call(&client, "getblockcount", json!([]))?;
            fill_prevouts(&client, &mut tx, tip)?;
            Some(tip + 1)
        }
    }
    .ok_or_else(|| failure(502, "bitcoind error", "no block height".to_string()))?;

    let fingerprint = serde_json::from_value(tx)
        .map_err(|e| e.to_string())
        .and_then(|tx| analyze_verbose(&tx, block_height as i32))
        .map_err(|e| failure(502, "analysis failed", e))?;
    Ok(json!({
        "txid": txid,
        "confirmed": block_hash.is_some(),
        "block_height": block_height,
        "block_hash": block_hash,
        "fingerprint": fingerprint,
    }))
}

/// Set `vin[].prevout` from the parent txs, in one batch.
///
/// bitcoind sets it only from block undo data, so mempool txs lack it.
fn fill_prevouts(client: &Client, tx: &mut Value, tip: i64) -> Result<(), Failure> {
    let Some(vins) = tx["vin"].as_array_mut() else {
        return Ok(());
    };
    let parents: Vec<String> = vins
        .iter()
        .filter_map(|vin| vin["txid"].as_str().map(String::from))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let params: Vec<_> = parents.iter().map(|p| raw(json!([p, 1]))).collect();
    let requests: Vec<_> = params
        .iter()
        .map(|p| client.build_request("getrawtransaction", Some(p)))
        .collect();
    let replies = client
        .send_batch(&requests)
        .map_err(|e| rpc_failure("getrawtransaction", e))?;
    let mut parent_txs = HashMap::new();
    for (parent, reply) in parents.into_iter().zip(replies) {
        let parent_tx: Value = reply
            .ok_or(jsonrpc::Error::WrongBatchResponseSize)
            .and_then(|r| r.result())
            .map_err(|e| rpc_failure("getrawtransaction", e))?;
        parent_txs.insert(parent, parent_tx);
    }
    for vin in vins.iter_mut() {
        // An input left without a prevout fails the analysis.
        let (parent, n) = match (
            vin["txid"].as_str().and_then(|p| parent_txs.get(p)),
            vin["vout"].as_u64(),
        ) {
            (Some(parent), Some(n)) => (parent, n as usize),
            _ => continue,
        };
        // An unconfirmed parent gets bitcoind's MEMPOOL_HEIGHT.
        let height = parent["confirmations"]
            .as_i64()
            .map_or(0x7FFF_FFFF, |c| tip - c + 1);
        vin["prevout"] = json!({
            "generated": parent["vin"][0].get("coinbase").is_some(),
            "height": height,
            "value": parent["vout"][n]["value"],
            "scriptPubKey": parent["vout"][n]["scriptPubKey"],
        });
    }
    Ok(())
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        422 => "Unprocessable Content",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "Service Unavailable",
    }
}

/// Answer the CGI request for `.../<txid>` on stdout.
pub fn cgi() {
    let path = std::env::var("PATH_INFO").unwrap_or_default();
    let txid = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_lowercase();
    let (status, cache, body) = match lookup(&txid) {
        Ok(body) => {
            let cache = if body["confirmed"] == true {
                "public, max-age=86400"
            } else {
                "no-store"
            };
            (200, cache, body)
        }
        Err(f) => {
            if let Some(detail) = &f.detail {
                eprintln!("lookup {txid}: {detail}");
            }
            (f.status, "no-store", json!({"error": f.message}))
        }
    };
    print!(
        "Status: {status} {}\r\nContent-Type: application/json\r\nCache-Control: {cache}\r\n\r\n{body}\n",
        reason(status)
    );
}
