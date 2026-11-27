import io
import os
import tempfile
import unittest
from contextlib import redirect_stdout
from unittest import mock

import lookup

TXID = "aa" * 32
PARENT = "bb" * 32
SPK = {"hex": "0014" + "11" * 20}


def fake_node(txs, height=100, headers=None):
    """An `rpc` stub answering from `txs`, a dict of txid to verbose tx."""
    headers = headers or {}
    seen = []

    def rpc(calls):
        seen.append(calls)
        replies = []
        for i, (method, params) in enumerate(calls):
            if method == "getrawtransaction":
                tx = txs.get(params[0])
                error = None if tx else {"code": -5, "message": "No such tx"}
                replies.append({"id": i, "result": tx, "error": error})
            elif method == "getblockcount":
                replies.append({"id": i, "result": height, "error": None})
            elif method == "getblockheader":
                replies.append({"id": i, "result": headers[params[0]], "error": None})
        return replies

    return rpc, seen


class LookupTest(unittest.TestCase):
    def setUp(self):
        self.analyzed = []
        patch = mock.patch.object(
            lookup,
            "analyze",
            lambda tx, h: self.analyzed.append((tx, h)) or {"seq": "rbf"},
        )
        patch.start()
        self.addCleanup(patch.stop)

    def run_lookup(self, txs, **kw):
        rpc, seen = fake_node(txs, **kw)
        with mock.patch.object(lookup, "rpc", rpc):
            return lookup.lookup(TXID), seen

    def assert_status(self, status, txid, txs):
        rpc, _ = fake_node(txs)
        with mock.patch.object(lookup, "rpc", rpc):
            with self.assertRaises(lookup.Failure) as e:
                lookup.lookup(txid)
        self.assertEqual(e.exception.status, status)

    def test_rejects_malformed_txid(self):
        for bad in ["", "zz" * 32, "aa" * 31, "aa" * 33, "AA" * 32]:
            self.assert_status(400, bad, {})

    def test_unknown_txid_is_404(self):
        self.assert_status(404, TXID, {})

    def test_coinbase_is_422(self):
        self.assert_status(422, TXID, {TXID: {"vin": [{"coinbase": "00"}]}})

    def test_confirmed_uses_block_height(self):
        tx = {"blockhash": "h", "vin": [{"txid": PARENT, "vout": 0, "prevout": {}}]}
        out, _ = self.run_lookup({TXID: tx}, headers={"h": {"height": 800000}})
        self.assertEqual(
            out,
            {
                "txid": TXID,
                "confirmed": True,
                "block_height": 800000,
                "block_hash": "h",
                "fingerprint": {"seq": "rbf"},
            },
        )

    def test_mempool_fills_prevouts_from_parents(self):
        parent = {
            "vout": [
                {"value": 0.1, "scriptPubKey": dict(SPK, type="x")},
                {"value": 0.29, "scriptPubKey": SPK},
            ]
        }
        tx = {
            "vin": [
                {"txid": PARENT, "vout": 1},
                {"txid": PARENT, "vout": 0},
            ]
        }
        out, seen = self.run_lookup({TXID: tx, PARENT: parent}, height=100)
        self.assertFalse(out["confirmed"])
        self.assertEqual(out["block_height"], 101)
        self.assertIsNone(out["block_hash"])
        # Two inputs from one parent fetch it once, in the same batch as the tip.
        self.assertEqual(
            seen[1], [("getblockcount", []), ("getrawtransaction", [PARENT, 1])]
        )
        [(sent, height)] = self.analyzed
        self.assertEqual(height, 101)
        self.assertEqual(
            [v["prevout"] for v in sent["vin"]],
            [
                {"value": 0.29, "scriptPubKey": SPK},
                {"value": 0.1, "scriptPubKey": SPK},
            ],
        )


class AuthTest(unittest.TestCase):
    def header(self, **env):
        with mock.patch.dict(os.environ, env, clear=True):
            return lookup.auth_header()

    def test_user_and_password(self):
        self.assertEqual(
            self.header(BITCOIN_RPC_USER="u", BITCOIN_RPC_PASSWORD="p"), "Basic dTpw"
        )

    def test_user_and_password_win_over_cookie(self):
        h = self.header(
            BITCOIN_RPC_USER="u",
            BITCOIN_RPC_PASSWORD="p",
            BITCOIN_RPC_COOKIE="/nonexistent",
        )
        self.assertEqual(h, "Basic dTpw")

    def test_cookie(self):
        with tempfile.NamedTemporaryFile("w", suffix=".cookie") as f:
            f.write("__cookie__:secret\n")
            f.flush()
            h = self.header(BITCOIN_RPC_COOKIE=f.name)
        self.assertEqual(h, "Basic X19jb29raWVfXzpzZWNyZXQ=")

    def test_missing_cookie_is_503(self):
        with self.assertRaises(lookup.Failure) as e:
            self.header(BITCOIN_RPC_COOKIE="/nonexistent/.cookie")
        self.assertEqual(e.exception.status, 503)

    def test_no_credentials_is_500(self):
        with self.assertRaises(lookup.Failure) as e:
            self.header(BITCOIN_RPC_USER="u")
        self.assertEqual(e.exception.status, 500)


class CgiTest(unittest.TestCase):
    def cgi(self, path, result=None, failure=None):
        def fake(txid):
            self.txid = txid
            if failure:
                raise failure
            return result

        out = io.StringIO()
        with (
            mock.patch.dict(os.environ, {"PATH_INFO": path}),
            mock.patch.object(lookup, "lookup", fake),
            redirect_stdout(out),
        ):
            lookup.cgi()
        return out.getvalue()

    def test_ok_response_is_cached_when_confirmed(self):
        out = self.cgi("/api/tx/" + TXID.upper(), result={"confirmed": True})
        self.assertEqual(self.txid, TXID)
        self.assertEqual(
            out,
            "Status: 200 OK\r\n"
            "Content-Type: application/json\r\n"
            "Cache-Control: public, max-age=86400\r\n"
            "\r\n"
            '{"confirmed": true}\n',
        )

    def test_failure_hides_detail(self):
        failure = lookup.Failure(503, "lookup unavailable", "read cookie: secret path")
        with mock.patch("sys.stderr", io.StringIO()) as err:
            out = self.cgi("/" + TXID, failure=failure)
        self.assertIn("Status: 503 Service Unavailable\r\n", out)
        self.assertIn("Cache-Control: no-store\r\n", out)
        self.assertTrue(out.endswith('{"error": "lookup unavailable"}\n'))
        self.assertNotIn("secret", out)
        self.assertIn("secret path", err.getvalue())


if __name__ == "__main__":
    unittest.main()
