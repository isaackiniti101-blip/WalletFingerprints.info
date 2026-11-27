"""Look up the wallet fingerprint facets of one txid.

Runs once per call. As `lookup TXID` it prints the result. Under CGI it takes
the txid from the last segment of PATH_INFO and writes an HTTP response.

Environment:
    BITCOIN_RPC_URL       bitcoind RPC endpoint, default http://127.0.0.1:8332
    BITCOIN_RPC_USER      with BITCOIN_RPC_PASSWORD, used when both are set
    BITCOIN_RPC_PASSWORD
    BITCOIN_RPC_COOKIE    bitcoind's .cookie file, read on every call otherwise
    ANALYZE_BIN           data-collection binary that provides `analyze`
"""

import base64
import http
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.request

TXID = re.compile(r"[0-9a-f]{64}")
RPC_NOT_FOUND = -5


class Failure(Exception):
    """A lookup that ends in an HTTP error.

    `message` goes to the client. `detail`, if any, goes only to stderr, which
    Caddy logs.
    """

    def __init__(self, status, message, detail=None):
        super().__init__(message)
        self.status = status
        self.message = message
        self.detail = detail


def auth_header():
    user = os.environ.get("BITCOIN_RPC_USER")
    password = os.environ.get("BITCOIN_RPC_PASSWORD")
    cookie = os.environ.get("BITCOIN_RPC_COOKIE")
    if user and password:
        creds = f"{user}:{password}"
    elif cookie:
        try:
            with open(cookie) as f:
                creds = f.read().strip()
        except OSError as e:
            # bitcoind deletes its cookie on shutdown, e.g. while a scan has the datadir.
            raise Failure(503, "lookup unavailable", f"read cookie: {e}")
    else:
        raise Failure(500, "lookup misconfigured", "no RPC credentials configured")
    return "Basic " + base64.b64encode(creds.encode()).decode()


def rpc(calls):
    """Send `calls`, a list of (method, params), as one batch.

    Returns bitcoind's replies in call order, each a dict with `result` and
    `error`.
    """
    url = os.environ.get("BITCOIN_RPC_URL", "http://127.0.0.1:8332")
    body = json.dumps(
        [{"id": i, "method": m, "params": p} for i, (m, p) in enumerate(calls)]
    ).encode()
    request = urllib.request.Request(
        url,
        body,
        {"Authorization": auth_header(), "Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(request, timeout=10) as response:
            replies = json.load(response)
    # A batch always answers 200, so any other status is auth or transport.
    except urllib.error.HTTPError as e:
        raise Failure(502, "bitcoind error", f"bitcoind HTTP {e.code}")
    except OSError as e:
        raise Failure(503, "lookup unavailable", f"bitcoind unreachable: {e}")
    return sorted(replies, key=lambda r: r["id"])


def call(calls):
    """Like `rpc`, but returns the results and fails on any RPC error."""
    replies = rpc(calls)
    for (method, _), reply in zip(calls, replies):
        if reply.get("error"):
            raise Failure(502, "bitcoind error", f"{method}: {reply['error']}")
    return [r["result"] for r in replies]


def analyze(tx, block_height):
    try:
        proc = subprocess.run(
            [os.environ["ANALYZE_BIN"], "analyze"],
            input=json.dumps({"tx": tx, "block_height": block_height}),
            capture_output=True,
            text=True,
            timeout=10,
        )
    except (OSError, KeyError, subprocess.TimeoutExpired) as e:
        raise Failure(502, "analysis failed", f"analyze: {e!r}")
    if proc.returncode:
        raise Failure(502, "analysis failed", f"analyze: {proc.stderr.strip()}")
    return json.loads(proc.stdout)


def lookup(txid):
    """Facets of `txid`, confirmed or in the mempool."""
    if not TXID.fullmatch(txid):
        raise Failure(400, "txid must be 64 hex characters")
    [reply] = rpc([("getrawtransaction", [txid, 2])])
    if reply.get("error"):
        if reply["error"].get("code") == RPC_NOT_FOUND:
            raise Failure(404, "transaction not found")
        raise Failure(502, "bitcoind error", f"getrawtransaction: {reply['error']}")
    tx = reply["result"]
    if "coinbase" in tx["vin"][0]:
        raise Failure(422, "coinbase transactions have no fingerprint")

    confirmed = "blockhash" in tx
    if confirmed:
        [header] = call([("getblockheader", [tx["blockhash"]])])
        block_height = header["height"]
    else:
        # bitcoind sets vin[].prevout only from block undo data, so mempool txs lack it.
        parents = sorted({vin["txid"] for vin in tx["vin"]})
        tip, *parent_txs = call(
            [("getblockcount", [])] + [("getrawtransaction", [p, 1]) for p in parents]
        )
        block_height = tip + 1
        vouts = {p: t["vout"] for p, t in zip(parents, parent_txs)}
        for vin in tx["vin"]:
            out = vouts[vin["txid"]][vin["vout"]]
            vin["prevout"] = {
                "value": out["value"],
                "scriptPubKey": {"hex": out["scriptPubKey"]["hex"]},
            }

    return {
        "txid": txid,
        "confirmed": confirmed,
        "block_height": block_height,
        "block_hash": tx.get("blockhash"),
        "fingerprint": analyze(tx, block_height),
    }


def cgi():
    txid = os.environ.get("PATH_INFO", "").rstrip("/").rsplit("/", 1)[-1].lower()
    try:
        body, status = lookup(txid), 200
        cache = "public, max-age=86400" if body["confirmed"] else "no-store"
    except Failure as e:
        if e.detail:
            print(f"lookup {txid}: {e.detail}", file=sys.stderr)
        body, status, cache = {"error": e.message}, e.status, "no-store"
    sys.stdout.write(
        f"Status: {status} {http.HTTPStatus(status).phrase}\r\n"
        "Content-Type: application/json\r\n"
        f"Cache-Control: {cache}\r\n"
        "\r\n"
        f"{json.dumps(body)}\n"
    )


def main():
    if "GATEWAY_INTERFACE" in os.environ:
        return cgi()
    if len(sys.argv) != 2:
        sys.exit("usage: lookup TXID")
    try:
        print(json.dumps(lookup(sys.argv[1].lower()), indent=2))
    except Failure as e:
        sys.exit(
            f"error {e.status}: {e.message}" + (f" ({e.detail})" if e.detail else "")
        )


if __name__ == "__main__":
    main()
