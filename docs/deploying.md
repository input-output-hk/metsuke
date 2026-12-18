# Deploying a server and an agent

What we run, as opposed to what an operator runs. The operator's side is the
quickstart the server renders at `/`, with `/details` behind it, and this file
does not repeat them.

`nix/e2e-test.nix` stands the whole thing up in one VM and is the reference
every value here was read against. When this file and that test disagree, the
test is right.

## The constraint that shapes the deployment

The agent refuses a plaintext `upload_url` unless it points at a loopback
address (`crates/metsuke/src/endpoint.rs`). The server speaks plain HTTP and has
no TLS of its own. So an agent on a different host than the server can only
reach it through something that terminates TLS, and standing that up is part of
deploying the server, not an afterthought.

The e2e test avoids this by putting both on one host and uploading to
`http://127.0.0.1:8080`. A real deployment does not get that.

The agent also refuses a `metrics_url` that is not loopback
([ADR 0007](adr/0007-agent-reads-only-loopback-prometheus.md)). The agent
therefore lives on the node host. That is not negotiable by configuration.

## Before anything is deployed

**The bucket and its IAM user.** Not in this repository. The server needs
`s3:PutObject`, `s3:GetObject` and `s3:ListBucket` on one bucket and nothing
else, plus KMS decrypt and generate scoped to the key alias if the bucket is
SSE-KMS. The server never creates a bucket and never deletes an object. Beads
issue `metsuke-4zo.15` holds the full list of protections the bucket wants.

**The credentials.** The server reads `AWS_ACCESS_KEY_ID` and
`AWS_SECRET_ACCESS_KEY` from its process environment, never from its config
file, which is what keeps the config Nix-managed and readable in the open. Put
them in a sops-managed file and hand it to the module as `environmentFile`. The
module asserts it is set whenever the archive is S3.

**The developer passwords.** One account per person, in one file the module
loads through systemd `LoadCredential`, so the service user never reads the
original path. The file is a TOML table:

```
alice = "..."
bob = "..."
```

Each developer takes their own line's value and puts it in a local file for
`metsuke-fetch`, created 0600 before the password is written into it, which is
what the analysis page hands them. A username is letters, digits, `-` and `_`,
which is a TOML bare key's alphabet, so no name has to be quoted; it is matched
exactly, so case counts. Adding or revoking one person is an edit to one line
of one encrypted file, and the server names the account in the log on every
pull and every refusal.

The usernames are the secret's, not the config's, so auditing who has access is
a decrypt rather than a look at the published config.

**The allowlist.** Generated offline, never hand-written:

```
metsuke-allowlist query \
  --socket-dir <db-sync socket dir> --dbname <db> --role <role> \
  --metadata-label 674 \
  --metadata-key musashinet_incentives_application_code \
  --statement-timeout 30sec > registrations.csv

metsuke-allowlist generate applications.csv registrations.csv \
  --code-column application_code \
  --pool-columns pool_id_1,pool_id_2,pool_id_3
```

The label and key are `METADATA_LABEL` and `METADATA_KEY` in
`crates/metsuke-server/src/applications.rs`, and the details page's application
code section shows an operator the same pair, rendered from those two. That is
the cross-check worth making: the pair here and the pair a pool is told to put
on chain have to agree, or every application lands in a metadata slot this
query does not read. `--statement-timeout` is a duration, not
milliseconds.

`query` reads the chain half off a db-sync. `generate` is offline and pure, so
its output is a file you can keep and diff, and it only keeps a pool whose
application code matches the code in its current on-chain registration. It
prints every pool it excluded, and its verdict, to stderr. Read that rather
than only the table. A run where nobody passes the gate is an error rather than
an empty table, because an empty allowlist stops every submission and otherwise
looks exactly like a program nobody joined. It emits the `[ingest.allowlist]`
table the server module's `settings.ingest.allowlist` expects.

**The Leios key roster.** Only where agents sign with a Leios key rather than a
cold key ([ADR 0011](adr/0011-leios-key-submissions.md)). Generated the same
way, from a node this time:

```
metsuke-roster query dijkstra \
  --socket-path <node socket> --testnet-magic <magic> > query-answer.json

metsuke-roster generate query-answer.json roster.json
```

`query` reads `cardano-cli <era> query pool-state --all-stake-pools`, which
needs a node of leios rc-2026w49a or later: rc-2026w49 refuses it as needing
NodeToClientV_23.

`query` needs `cardano-cli` on `PATH`, and the era is a positional because
`latest` is not the era a Leios network answers in. `generate` takes the
destination rather than writing to stdout, because it puts the file in place by
rename; do not redirect it over a roster the server is reading. ADR 0011 has why
the swap has to be a rename.

Those two commands are what `services.metsuke-server.roster` runs on a timer, so
a deployment sets that rather than running them by hand. It needs the node
socket and its group, the era, and the network, and it writes
`/var/lib/metsuke-roster/roster.json`, which is the path
`settings.ingest.leios_roster` has to name; the module refuses any other. On a
cardano-parts host the socket pair is
`config.services.cardano-node.socketPath 0` and
`config.services.cardano-node.socketGroup`. Run the commands by hand only to
look at what the chain says; the server re-reads the file when it changes, so a
new roster needs no restart.

Setting `leios_roster` without enabling the timer builds, with a warning: the
file is then whatever last wrote it, and a roster nobody refreshes refuses every
pool that rotated.

Set `interval` to once an epoch; ADR 0011's stale-roster consequence is what a
slower one costs, and it costs nothing to run more often. The roster carries
the epoch and slot it was taken at, and the server logs them at startup and at
every reload: that pair is what says whether a refusal is a stale roster or a
key the chain really does not register.

Leave the setting out entirely on a network with no Leios keys. Absent means
Leios-signed submissions are refused with a reason, which is the right answer;
an empty roster would be the same refusal with a worse one.

## Network respins

1. If the old deployment still accepts uploads, let agents drain their queues.
   Then stop agents whose pool ID will change.
2. Refresh the server allowlist from the new registrations and replace any
   manual pool IDs. The roster supplies keys for pools, but cannot grant access.
3. Use the new node's CLI. Once synced, run `systemctl start metsuke-roster.service`
   and verify the new pool IDs (hex), keys and tip in the roster file. A failed
   refresh leaves the previous file in place.
4. Set each affected agent's `pool_id` and matching signing key. Give it a fresh
   `spool_path`, for example `/var/lib/metsuke/spool-<new-pool-id>.sqlite`.
   Keep the old database and any SQLite sidecar files together. Queued rows
   already carry the old pool ID and cannot be sent under the new one.
5. Start the agents and check that the server accepts uploads for the new IDs.

Keep the existing spool for a software upgrade or signing key rotation when
the pool and agent IDs stay the same.

## The server host

Import `nixosModules.metsuke-server`. The module defaults `package`, so the
three values that are ours to supply are these:

```nix
services.metsuke-server = {
  enable = true;
  developerPasswordFile = <sops path>;
  environmentFile = <sops path holding the two AWS variables>;
  settings = { ... };
};
```

`settings` mirrors `contrib/server.example.toml` field for field. That file is
the one to copy from, and it is the only place either the values or the reason
for each is written down, because a test reads it.

Four of its fields are decisions rather than defaults. Bind `listen` to
loopback and put a TLS terminator in front of it. `metrics.listen` is a second
loopback port, which only a scraper on the host reads and nothing proxies; keep
`metrics.connection_timeout_ms` well under that scraper's `scrape_timeout`.
`archive.s3` names the bucket and region the step above created.
`ingest.allowlist` is the generated table, never a hand-written one.

`settings.downloads` names store paths, so where those builds come from is a
deployment decision rather than a value to copy. Take them from a second
metsuke input pinned to the agent's release tag, and leave the input the server
itself is built from tracking whatever you deploy:

The agent and the fetch tool are tagged apart, so that is one pin each:

```nix
inputs.metsuke.url = "github:input-output-hk/metsuke";
inputs.metsuke-client.url = "github:input-output-hk/metsuke/client-v1.0.0";
inputs.metsuke-fetch.url = "github:input-output-hk/metsuke/fetch-v0.2.0";
```

```nix
services.metsuke-server.settings.downloads =
  let
    client = inputs.metsuke-client.packages.x86_64-linux;
    fetch = inputs.metsuke-fetch.packages.x86_64-linux;
  in {
    metsuke-static-x86_64-linux = "${client.metsuke-static-x86_64-linux}/bin/metsuke";
    metsuke-static-aarch64-linux = "${client.metsuke-static-aarch64-linux}/bin/metsuke";
    metsuke-fetch-static-x86_64-linux = "${fetch.metsuke-fetch-static-x86_64-linux}/bin/metsuke-fetch";
    metsuke-fetch-static-aarch64-linux = "${fetch.metsuke-fetch-static-aarch64-linux}/bin/metsuke-fetch";
  };
```

All four read `packages.x86_64-linux`, the aarch64 builds included, because
that is where they are cross-built and where the release's own were built.
`packages.aarch64-linux` holds a build of the same name that is a different
derivation, so taking one from there serves bytes no release published.

Every build records the commit it came from. Downloads taken from the server's
own input therefore change bytes whenever anything in that repository does,
including a fix that never touches the agent, and the digests the onboarding
page prints move with them. Pinned to a tag they are that release's bytes and
stay so across server deploys.

Three inputs to one repository is the cost of the versions being independent.
Leave what a release input locks alone, `metsuke-client.inputs.nixpkgs` and the
rest of them: a release build is the release's bytes only when it is built from
the inputs its own tag locked.

Before a crate has a release to pin, its input follows the one the server is
built from:

```nix
inputs.metsuke-client.follows = "metsuke";
```

That serves the build the deployment would have served anyway, and leaves the
digest step in `docs/releasing.md` nothing to compare until the tag exists.

The service runs under `DynamicUser` with `ProtectSystem=strict` and a
`StateDirectory` of `/var/lib/metsuke-server`. A filesystem archive, if you use
one instead of S3, has to have its root under that path, and the module asserts
it.

`settings.developer.password_file` defaults to the path `LoadCredential` puts
the accounts at. Leave it alone.

The shipped rate limits are a runaway-agent backstop, not abuse control, and
`contrib/server.example.toml` states what headroom they assume. Beads
`metsuke-4zo.108` is where the measured numbers will land once the scrape
cadence is settled. Until then they are guesses.

### Minimum agent version

Deploy the `client-v0.2.3` downloads with or before `server-v0.3.1`.
The new server immediately refuses both logs and metrics from older agents
with HTTP 403. Look for `update_required` in the refusal counter.
Keep each agent's spool in place across a software upgrade so retained rows can
be retried. For changed pool IDs, follow the [respin steps](#network-respins).
Operators must restart the agent after replacing it.

When upgrading a node, check `/details#traces`. If an old `[log]` section
sets `namespace_roots`, `namespaces` or `exclude_namespaces`, remove the
overrides to inherit the defaults or update them together. Check node
tracing too. `LeiosDB.Stats` should appear even between rounds.
A successful metrics upload alone cannot confirm trace coverage.

## The node host

cardano-node exposes nothing to scrape until its `TraceOptions` root entry names
a `PrometheusSimple` backend on loopback. The details page has the snippet and
the rule for merging it in, under the node's metrics endpoint, and
`instructions.rs` has the reason behind that rule. Follow the page here rather
than improvising, the failure it warns about is silent.

Then import `nixosModules.metsuke`:

```nix
services.metsuke = {
  enable = true;
  signingKeyFile = <the pool's cold.skey, or its bls.skey>;
  settings = {
    pool_id = "pool1...";
    agent_id = "relay-1";
    metrics_url = "http://127.0.0.1:<the PrometheusSimple port>/metrics";
    upload_url = "https://<the server's public name>/v1/submit";
  };
};
```

Everything else has a shipped default and the module omits an unset field from
the TOML so the crate's own default applies. `contrib/config.example.toml` is
what those defaults are.

Leave `settings.log` out unless you want the node's trace stream. Setting it
adds `SupplementaryGroups=systemd-journal` and turns `ProcSubset=pid` into
`ProcSubset=all`, and that group reads every unit's journal on the host. That is
the entire privilege difference and it is the reason
[ADR 0010](adr/0010-log-based-trace-collection.md) made the feature opt-in.

The module offers only `source = "journald"`. The other source, `"pipe"`, puts
the agent downstream of the node on a shell pipeline, so it is the node's unit
that changes and the agent has none of its own; a module that rendered it would
give the agent `/dev/null` for stdin and respawn it forever on the EOF. Nothing
here stops a NixOS host running that shape, but it is the node's unit to write,
and `contrib/node-pipe.conf` has the line.

It adds no group at all, which is why an operator who must not grant
`systemd-journal` reaches for it. That is not the same as costing nothing. The
agent becomes a process of the node's unit, so it runs under that unit's user,
sandbox and groups rather than the ones `contrib/metsuke.service` sets. And the
drop-in's `LoadCredential=` puts the signing key where every process of that
unit can read it, cardano-node included. Tell such an operator to bring a Leios
key.

The agent's spool has to be under `/var/lib/metsuke`, which the module asserts.

Either key signs. The cold key needs no roster on the server and is what a
submission is attributed by on its own, forever; the Leios key needs the pool
on a roster the server has, and is what a host that must not hold the cold key
signs with. Which one a file is comes from its TextEnvelope `type` and not from
its bytes, for the reason `metsuke::keys` states. The agent refuses anything
that is neither, at startup, naming what it found. ADR 0011 has what each
costs.

### What the agent host has to be allowed to reach

Two things leave the node host. Outbound HTTPS to the server, and outbound UDP
123 to whatever `sntp_servers` names, which defaults to
`time.cloudflare.com:123`. The SNTP query is the only source of
`clock_offset_ms`. Block it and every scrape reports a null offset instead of
failing, so this is a firewall rule that goes wrong quietly. Set
`sntp_servers = []` deliberately if the host has no such egress, rather than
leaving the default to time out on every tick.

## Confirming it works

On the node host, the quickstart's check step has this and the lines a working
agent prints:

```
journalctl -u metsuke -f
```

On the server host, the archive is the answer:

```
metsuke-server verify-archive --config /etc/metsuke-server/config.toml
```

It fetches every stored object and re-verifies its signature.

From a developer machine, pull it back:

```
metsuke-fetch list --server https://<server> --user <your account> \
  --password-file <path> --timeout-ms 30000

metsuke-fetch sync --server https://<server> --user <your account> \
  --password-file <path> --timeout-ms 30000 \
  --state ./metsuke.state --into ./downloads
```

`sync` prints the duckdb read that matches what it downloaded.
[`docs/reading-the-archive.md`](reading-the-archive.md) says why that read is
not the obvious one.

## On a cardano-parts host

cardano-playground and anything else built from cardano-parts brings its own
assumptions, and two of them meet ours.

**Credentials.** There is no static IAM user anywhere in cardano-playground.
AWS access on its EC2 nodes is SSO and instance roles. The server calls
`Credentials::from_env`, and the S3 client does no instance-metadata lookup, so
an instance profile is unusable and the deploy needs a static key pair against
that convention. Beads `metsuke-4zo.125` is the fix, `metsuke-4zo.15` is the
key pair in the meantime.

**Tracing.** cardano-parts sets `useLegacyTracing = mkDefault false`, so the
node forwards its traces to `cardano-tracer` over a socket rather than writing
them itself. ADR 0010 assumes the node's own journal carries the trace lines,
and on playground it still does (`metsuke-4zo.126`): forwarding does not take
the lines out of journald, which keeps them in machine format for the agent's
namespace selection to read. So `source = "journald"` with `journal_unit` is
the source that works on a cardano-parts host. The metrics side already agrees:
cardano-parts defaults
`cardanoNodePrometheusExporterPort` to 12798, which is the port the shipped
example config scrapes.

## What is not covered here

There is no monitoring of the agents themselves. Nothing currently notices an
agent that stopped reporting, and the server publishes no ingest counters. Those
are beads `metsuke-4zo.110`, `metsuke-4zo.109` and `metsuke-4zo.111`, and until
they are done a silent agent is found by someone looking.

The developer routes carry no rate limit, so a leaked developer password bills
the bucket at whatever rate the credential holder can manage. That is beads
`metsuke-4zo.74`. Treat the password accordingly.
