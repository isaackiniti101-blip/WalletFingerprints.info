//! Blocking JSON-RPC client for reading blocks from a running Bitcoin Core node.

use std::path::Path;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use bitcoin::{Amount, OutPoint, ScriptBuf, Transaction, TxOut, Txid, consensus};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::CliChainType;

/// Default per-call timeout. A verbosity-3 block runs to tens of MB
pub(crate) const DEFAULT_TIMEOUT_SECS: u64 = 120;

pub(crate) struct Rpc {
    agent: ureq::Agent,
    url: String,
    auth: String,
}

/// `getblockchaininfo`, the fields the scan needs.
#[derive(Deserialize)]
pub(crate) struct ChainInfo {
    pub(crate) chain: CliChainType,
    /// Tip height.
    pub(crate) blocks: i32,
}

/// A block's txs with the outputs each one spends, as `analyze_txs` takes them.
pub(crate) struct Block {
    pub(crate) prev_hash: Option<String>,
    pub(crate) txs: Vec<Transaction>,
    /// `prevouts[i]` are the outputs spent by `txs[i]`; empty for the coinbase.
    pub(crate) prevouts: Vec<Vec<TxOut>>,
}

#[derive(Deserialize)]
struct RpcReply<T> {
    result: Option<T>,
    error: Option<RpcError>,
}

#[derive(Deserialize)]
struct RpcError {
    code: i64,
    message: String,
}

/// `getblock` at verbosity 3: each tx's raw bytes plus the outputs its inputs spend.
#[derive(Deserialize)]
struct RpcBlock {
    previousblockhash: Option<String>,
    tx: Vec<RpcTx>,
}

#[derive(Deserialize)]
struct RpcTx {
    #[serde(
        rename = "hex",
        with = "consensus::serde::With::<consensus::serde::Hex>"
    )]
    tx: Transaction,
    vin: Vec<RpcVin>,
}

#[derive(Deserialize)]
struct RpcVin {
    /// The outpoint this input spends; `txid` and `vout` are absent on the coinbase input.
    txid: Option<Txid>,
    vout: Option<u32>,
    /// Absent on the coinbase input.
    prevout: Option<RpcPrevout>,
}

#[derive(Deserialize)]
struct RpcPrevout {
    #[serde(with = "bitcoin::amount::serde::as_btc")]
    value: Amount,
    #[serde(rename = "scriptPubKey")]
    script_pubkey: RpcScript,
}

#[derive(Deserialize)]
struct RpcScript {
    hex: ScriptBuf,
}

impl RpcBlock {
    fn into_block(self) -> Result<Block, String> {
        let mut txs = Vec::with_capacity(self.tx.len());
        let mut prevouts = Vec::with_capacity(self.tx.len());
        for (tx_index, rpc_tx) in self.tx.into_iter().enumerate() {
            let spent = if rpc_tx.tx.is_coinbase() {
                Vec::new()
            } else {
                if rpc_tx.vin.len() != rpc_tx.tx.input.len() {
                    return Err(format!(
                        "prevout count mismatch for tx {tx_index}: {} RPC inputs vs {} transaction inputs",
                        rpc_tx.vin.len(),
                        rpc_tx.tx.input.len()
                    ));
                }
                rpc_tx
                    .vin
                    .into_iter()
                    .zip(&rpc_tx.tx.input)
                    .enumerate()
                    .map(|(input_index, (vin, input))| {
                        let prevout = vin.prevout.ok_or_else(|| {
                            format!("no prevout for tx {tx_index}; the node lacks the undo data")
                        })?;
                        let spent = vin
                            .txid
                            .zip(vin.vout)
                            .map(|(txid, vout)| OutPoint { txid, vout });
                        if spent != Some(input.previous_output) {
                            let named = spent.map_or("no outpoint".to_string(), |o| o.to_string());
                            return Err(format!(
                                "prevout for tx {tx_index} input {input_index} is for {named}, \
                                 but the input spends {}",
                                input.previous_output
                            ));
                        }
                        Ok(TxOut {
                            value: prevout.value,
                            script_pubkey: prevout.script_pubkey.hex,
                        })
                    })
                    .collect::<Result<Vec<_>, String>>()?
            };
            txs.push(rpc_tx.tx);
            prevouts.push(spent);
        }
        Ok(Block {
            prev_hash: self.previousblockhash,
            txs,
            prevouts,
        })
    }
}

impl Rpc {
    /// `auth_file`'s first line is `user:password`, as in the node's cookie file.
    /// `timeout` bounds each whole call, reading the reply included.
    pub(crate) fn new(url: &str, auth_file: &Path, timeout: Duration) -> Result<Self, String> {
        let text = std::fs::read_to_string(auth_file)
            .map_err(|e| format!("read {}: {e}", auth_file.display()))?;
        let userpass = text.lines().next().unwrap_or("").trim();
        let valid_userpass = userpass
            .split_once(':')
            .is_some_and(|(user, password)| !user.is_empty() && !password.is_empty());
        if !valid_userpass {
            return Err(format!(
                "{}: first line is not a non-empty user:password",
                auth_file.display()
            ));
        }
        let config = ureq::Agent::config_builder()
            // bitcoind answers a failed call with HTTP 500 and the error in the body.
            .http_status_as_error(false)
            .timeout_global(Some(timeout))
            .build();
        Ok(Self {
            agent: ureq::Agent::new_with_config(config),
            url: url.to_string(),
            auth: format!("Basic {}", BASE64.encode(userpass)),
        })
    }

    pub(crate) fn chain_info(&self) -> Result<ChainInfo, String> {
        self.call("getblockchaininfo", json!([]))
    }

    pub(crate) fn block_hash(&self, height: i32) -> Result<String, String> {
        self.call("getblockhash", json!([height]))
    }

    /// Fetch block `hash`. Needs the node to still hold the block's undo data.
    pub(crate) fn block(&self, hash: &str) -> Result<Block, String> {
        let block: RpcBlock = self.call("getblock", json!([hash, 3]))?;
        block.into_block().map_err(|e| format!("block {hash}: {e}"))
    }

    fn call<T: DeserializeOwned>(&self, method: &str, params: Value) -> Result<T, String> {
        let body = json!({ "jsonrpc": "1.0", "id": 0, "method": method, "params": params });
        let res = self
            .agent
            .post(&self.url)
            .header("Authorization", self.auth.as_str())
            .header("Content-Type", "application/json")
            .send(body.to_string())
            .map_err(|e| format!("{method} via {}: {e}", self.url))?;
        let status = res.status();
        if status == 401 {
            return Err(format!(
                "{method}: {} rejected the RPC credentials",
                self.url
            ));
        }
        // A verbosity-3 block runs to tens of MB, past `read_to_string`'s 10 MB limit.
        let reply: RpcReply<T> = serde_json::from_reader(res.into_body().into_reader())
            .map_err(|e| format!("{method}: HTTP {status}: {e}"))?;
        match (reply.result, reply.error) {
            (_, Some(err)) => Err(format!("{method}: {} (code {})", err.message, err.code)),
            (Some(result), None) => Ok(result),
            // `Option` reads a `null` result as `None`; it is still valid for a `T` that allows null.
            (None, None) => serde_json::from_value(Value::Null)
                .map_err(|_| format!("{method}: reply has no result")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread;

    use bitcoin::hashes::Hash;

    use super::*;

    fn chain(name: &str) -> Result<CliChainType, serde_json::Error> {
        serde_json::from_value::<ChainInfo>(json!({ "chain": name, "blocks": 0 }))
            .map(|info| info.chain)
    }

    fn tx(previous_output: bitcoin::OutPoint) -> Transaction {
        Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![bitcoin::TxIn {
                previous_output,
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(1_000),
                script_pubkey: ScriptBuf::new(),
            }],
        }
    }

    /// A verbosity-3 reply decodes into txs plus prevouts aligned with them.
    #[test]
    fn block_reply_decodes() {
        let coinbase = tx(bitcoin::OutPoint::null());
        let spend = tx(bitcoin::OutPoint::new(coinbase.compute_txid(), 0));
        let script = "0014".to_string() + &"ab".repeat(20);
        let reply = json!({
            "previousblockhash": "00ff",
            "tx": [
                { "hex": consensus::encode::serialize_hex(&coinbase), "vin": [{ "coinbase": "51" }] },
                {
                    "hex": consensus::encode::serialize_hex(&spend),
                    "vin": [{
                        "txid": coinbase.compute_txid().to_string(),
                        "vout": 0,
                        "prevout": { "value": 0.0015, "scriptPubKey": { "hex": script } }
                    }]
                }
            ]
        });

        let block = serde_json::from_value::<RpcBlock>(reply)
            .unwrap()
            .into_block()
            .unwrap();
        assert_eq!(block.prev_hash.as_deref(), Some("00ff"));
        assert_eq!(block.txs, vec![coinbase, spend]);
        assert!(block.prevouts[0].is_empty());
        assert_eq!(block.prevouts[1].len(), 1);
        assert_eq!(block.prevouts[1][0].value, Amount::from_sat(150_000));
        assert_eq!(block.prevouts[1][0].script_pubkey.to_hex_string(), script);
    }

    /// A non-coinbase input without a prevout means the node pruned the undo data.
    #[test]
    fn missing_prevout_is_an_error() {
        let spend = tx(bitcoin::OutPoint::new(
            bitcoin::Txid::from_byte_array([1; 32]),
            0,
        ));
        let reply = json!({
            "tx": [{ "hex": consensus::encode::serialize_hex(&spend), "vin": [{}] }]
        });
        let err = serde_json::from_value::<RpcBlock>(reply)
            .unwrap()
            .into_block()
            .err()
            .unwrap();
        assert!(err.contains("undo data"), "{err}");
    }

    /// Prevouts pair with inputs by position, so each must name the outpoint its input spends.
    #[test]
    fn prevout_must_be_for_the_spent_outpoint() {
        let spent = bitcoin::OutPoint::new(bitcoin::Txid::from_byte_array([1; 32]), 0);
        let spend = tx(spent);
        let prevout = json!({ "value": 0.001, "scriptPubKey": { "hex": "51" } });
        let decode = |vin: Value| {
            serde_json::from_value::<RpcBlock>(json!({
                "tx": [{ "hex": consensus::encode::serialize_hex(&spend), "vin": [vin] }]
            }))
            .unwrap()
            .into_block()
        };

        let right =
            decode(json!({ "txid": spent.txid.to_string(), "vout": 0, "prevout": prevout }));
        assert!(right.is_ok(), "{:?}", right.err());

        for vin in [
            json!({ "txid": spent.txid.to_string(), "vout": 1, "prevout": prevout }),
            json!({ "txid": bitcoin::Txid::from_byte_array([2; 32]).to_string(), "vout": 0, "prevout": prevout }),
            json!({ "prevout": prevout }),
        ] {
            let err = decode(vin).err().unwrap();
            assert!(err.contains("but the input spends"), "{err}");
        }
    }

    #[test]
    fn rpc_inputs_must_align_with_transaction_inputs() {
        let spend = tx(bitcoin::OutPoint::new(
            bitcoin::Txid::from_byte_array([1; 32]),
            0,
        ));
        let reply = json!({
            "tx": [{ "hex": consensus::encode::serialize_hex(&spend), "vin": [] }]
        });
        let err = serde_json::from_value::<RpcBlock>(reply)
            .unwrap()
            .into_block()
            .err()
            .unwrap();
        assert!(err.contains("prevout count mismatch"), "{err}");
    }

    #[test]
    fn chain_names_match_bitcoin_core() {
        assert!(matches!(chain("main"), Ok(CliChainType::Mainnet)));
        assert!(matches!(chain("test"), Ok(CliChainType::Testnet)));
        assert!(matches!(chain("testnet4"), Ok(CliChainType::Testnet)));
        assert!(matches!(chain("signet"), Ok(CliChainType::Signet)));
        assert!(matches!(chain("regtest"), Ok(CliChainType::Regtest)));
        assert!(chain("mainnet").is_err());
    }

    /// Answers one connection per reply with that status and body, and sends back each
    /// request it read. Replies close the connection, so every call opens a new one.
    fn fake_node(replies: Vec<(u16, &'static str)>) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (requests, received) = mpsc::channel();
        thread::spawn(move || {
            for (status, body) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                requests.send(read_request(&mut stream)).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        (url, received)
    }

    fn read_request(stream: &mut TcpStream) -> String {
        let mut reader = BufReader::new(stream);
        let (mut request, mut len) = (String::new(), 0);
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                len = value.trim().parse().unwrap();
            }
            request.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        let mut body = vec![0; len];
        reader.read_exact(&mut body).unwrap();
        request + &String::from_utf8(body).unwrap()
    }

    fn header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
        request.lines().find_map(|line| {
            let (n, v) = line.split_once(':')?;
            n.eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }

    fn auth_file(contents: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(contents.as_bytes()).unwrap();
        file
    }

    fn client(url: &str, name: &str) -> Rpc {
        let auth = auth_file("user:pass\n");
        Rpc::new(url, auth.path(), Duration::from_secs(5))
            .map_err(|err| format!("{name}: {err}"))
            .unwrap()
    }

    #[test]
    fn call_sends_credentials_and_reads_result() {
        let (url, requests) = fake_node(vec![(200, r#"{"result":"00ab","error":null,"id":0}"#)]);
        let auth = auth_file("user:pass\nignored:line\n");
        let rpc = Rpc::new(&url, auth.path(), Duration::from_secs(5)).unwrap();
        assert_eq!(rpc.block_hash(7).unwrap(), "00ab");

        let request = requests.recv().unwrap();
        // base64("user:pass"); only the auth file's first line counts.
        assert_eq!(
            header(&request, "authorization"),
            Some("Basic dXNlcjpwYXNz")
        );
        let body: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["method"], "getblockhash");
        assert_eq!(body["params"], json!([7]));
    }

    #[test]
    fn rpc_error_is_reported() {
        let (url, _requests) = fake_node(vec![(
            500,
            r#"{"result":null,"error":{"code":-5,"message":"Block not found"},"id":0}"#,
        )]);
        let err = client(&url, "rpc_error").block_hash(7).unwrap_err();
        assert_eq!(err, "getblockhash: Block not found (code -5)");
    }

    #[test]
    fn malformed_rpc_json_is_reported() {
        let (url, _requests) = fake_node(vec![(200, "not json")]);
        let err = client(&url, "malformed_json").chain_info().err().unwrap();
        assert!(err.starts_with("getblockchaininfo: HTTP 200"), "{err}");
    }

    #[test]
    fn rejected_credentials_are_reported() {
        let (url, _requests) = fake_node(vec![(401, "")]);
        let err = client(&url, "rejected").chain_info().err().unwrap();
        assert!(err.contains("rejected the RPC credentials"), "{err}");
    }

    #[test]
    fn null_result_needs_a_type_that_allows_it() {
        let null = r#"{"result":null,"error":null,"id":0}"#;
        let (url, _requests) = fake_node(vec![(200, null), (200, null)]);
        let rpc = client(&url, "null_result");
        assert_eq!(rpc.call::<Option<String>>("stop", json!([])), Ok(None));
        let err = rpc.call::<String>("stop", json!([])).unwrap_err();
        assert!(err.contains("no result"), "{err}");
    }

    #[test]
    fn unreachable_node_is_reported() {
        let url = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        let err = client(&url, "unreachable").chain_info().err().unwrap();
        assert!(
            err.starts_with(&format!("getblockchaininfo via {url}")),
            "{err}"
        );
    }

    #[test]
    fn stalled_node_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            let _held = listener.accept().unwrap();
            thread::sleep(Duration::from_secs(10));
        });
        let auth = auth_file("user:pass");
        let rpc = Rpc::new(&url, auth.path(), Duration::from_millis(200)).unwrap();
        let started = std::time::Instant::now();
        let err = rpc
            .chain_info()
            .err()
            .expect("stalled RPC response should time out");
        assert!(
            err.to_ascii_lowercase().contains("timed out")
                || err.to_ascii_lowercase().contains("timeout"),
            "expected a timeout error, got: {err}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn auth_file_must_hold_user_password() {
        let url = "http://127.0.0.1:1";
        let timeout = Duration::from_secs(1);
        for contents in ["justapassword\n", ":password\n", "user:\n", "\n"] {
            let auth = auth_file(contents);
            let err = Rpc::new(url, auth.path(), timeout).err().unwrap();
            assert!(
                err.contains("first line is not a non-empty user:password"),
                "{err}"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.cookie");
        let err = Rpc::new(url, &missing, timeout).err().unwrap();
        assert!(err.starts_with("read "), "{err}");
    }
}
