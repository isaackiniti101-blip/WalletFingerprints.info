# Server

Caddy, in Docker, serves `public/fingerprints.json` and answers
`/api/tx/<txid>` by running data-collection's [`lookup`](../data-collection/README.md#txid-lookup)
once per request.

## Deploy

1. bitcoind on the same host, with `txindex=1` and RPC on 127.0.0.1. To use
   its cookie, give it a cookie file in a directory of its own, such as
   `-rpccookiefile=/var/lib/bitcoind-cookie/.cookie`. Mounting the cookie file
   itself would keep the old one after a restart.
2. Build the lookup. The symlink is a GC root; the container runs it from the
   host's `/nix/store`.
   ```bash
   nix build .#lookup -o lookup-result
   ```
3. Set `.env`:
   ```bash
   DOMAIN=dolos.media.mit.edu
   BITCOIN_RPC_URL=http://127.0.0.1:8332
   BITCOIN_COOKIE_DIR=/var/lib/bitcoind-cookie
   # or, instead of the cookie
   BITCOIN_RPC_USER=...
   BITCOIN_RPC_PASSWORD=...
   ```
4. `docker compose up -d --build`. Moving to host networking means recreating
   an existing container (`--force-recreate`), a short outage.

Caddy uses host networking so the lookup reaches bitcoind on 127.0.0.1. That
also puts Caddy's admin API on the host's `localhost:2019`.

Lookups answer 503 while bitcoind is down, for instance during a
data-collection scan of its datadir.
