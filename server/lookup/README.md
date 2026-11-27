# Txid lookup

`lookup` prints the wallet fingerprint facets of one transaction, confirmed or
in the mempool. It asks bitcoind for the tx and its prevouts, then runs
data-collection's `analyze` on it. Caddy runs it once per `/api/tx/<txid>`
request as a CGI script; nothing stays running between requests.

The node needs `txindex=1` and RPC. It can't run while a data-collection scan
has its datadir open, so lookups answer 503 during a scan.

```bash
# regtest; give either a cookie file or a user and password
BITCOIN_RPC_URL=http://127.0.0.1:18443 \
BITCOIN_RPC_COOKIE=~/.bitcoin/regtest/.cookie \
  nix run .#lookup -- <txid>

BITCOIN_RPC_USER=user BITCOIN_RPC_PASSWORD=pass nix run .#lookup -- <txid>
```

`BITCOIN_RPC_URL` defaults to `http://127.0.0.1:8332`. A user and password win
when both are set; otherwise the cookie is read on every call, so a bitcoind
restart needs no reload.

Output:

```json
{"txid": "…", "confirmed": true, "block_height": 800000, "block_hash": "…",
 "fingerprint": {"version": "2", "seq": "rbf", "lock": "height_delta_1", …}}
```

Errors: 400 malformed txid, 404 unknown txid, 422 coinbase, 503 bitcoind
unreachable, 502 any other RPC or analysis failure, 500 no credentials.
For a mempool tx the locktime is judged against the next block.

Tests: `python3 -m unittest test_lookup`, also run by `nix flake check`.
