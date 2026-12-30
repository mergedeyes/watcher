# Nodes

A **node** is a Watcher at another site, for example in a customer's
network or a branch office. It connects to a central Watcher, the **hub**.
The node always dials out to the hub, so the node's site needs no open
ports. The hub needs one port that nodes can reach (7443 by default).

The node runs the checks of the hosts at its site and sends the results to
the hub. You configure everything on the hub, and see everything there.

*Not yet:* the hub doesn't alert when a node or its connection is down, and
hosts behind it don't become UNREACHABLE. See
[While the connection is down](#while-the-connection-is-down).

## How it works

- You add a node on the hub. The hub makes a **join token**: a one-time
  password that works for 24 hours.
- On the node's machine, `watcher node join` uses the token once. The hub
  gives the node a certificate, and from then on the node logs in with it.
- The node keeps one connection to the hub open and connects again when it
  drops: after 2 seconds, then waiting longer each time, up to a minute.
- Over this connection, the hub sends the node its checks, and again
  whenever they change. The node sends back every result. States,
  notifications, history and graphs are all on the hub.

The hub has its own small certificate authority (CA) for this, in
`data_dir/ca/`. It signs the certificates of the hub and of its nodes. A
node trusts only this CA: the join token contains its fingerprint, so a
node can't be tricked into joining the wrong server. Both sides check each
other's certificate on every connection (mutual TLS).

## Set up a hub

1. Set the role in `watcher.toml`. A hub needs a database: it keeps its
   nodes there.

   ```toml
   role = "hub"

   [database]
   url = "postgres://watcher:secret@localhost/watcher"

   [hub]
   listen = "0.0.0.0:7443"
   url = "https://hub.example.com:7443"
   ```

   `url` is the address nodes use to reach the hub. It goes into the join
   commands. Without it, the hub uses the host of `public_url`, else the
   `listen` address unless it is `0.0.0.0`, else this machine's name; with
   the port of `listen`. See
   [`[hub]`](../reference/watcher-toml.md#hub).
2. Open the port in the firewall for the nodes' addresses.
3. Restart Watcher. The log shows where nodes connect:

   ```
   INFO nodes connect on 0.0.0.0:7443 as https://hub.example.com:7443
   ```

## Add a node

1. On the hub, open **Nodes** (under System) and add the node with a name,
   for example `branch-office`. Names have up to 64 letters, digits, `.`,
   `_` and `-`. `local` is taken: it means the hub itself. Or on the
   command line:

   ```sh
   watcher node add branch-office
   ```

2. Copy the join command that appears. It looks like this:

   ```
   watcher node join https://hub.example.com:7443 --token wj_…
   ```

3. [Install Watcher](../install.md#build) on the node's machine. It needs
   no database.
4. Run the join command there, as the user that will run the node. Add
   `-c` to choose where `watcher.toml` goes, for example
   `-c /etc/watcher/watcher.toml`. Without it, the command uses
   `./watcher.toml` or `/etc/watcher/watcher.toml`, whichever exists, and
   creates `./watcher.toml` if neither does.

   ```
   Joined the hub at https://hub.example.com:7443 as node branch-office.
   Key and certificates: data/node
   Start the node with: watcher run
   ```

   The command writes the node's key and certificates to `data_dir/node/`
   and sets `role = "node"` and the hub's address in `watcher.toml`.
5. Start the node: `watcher run`, or as a [systemd service](../install.md#systemd).
   The Nodes page on the hub shows it as CONNECTED.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="../images/nodes-dark.png">
    <img src="../images/nodes.png" alt="The Nodes page: a join command to copy, and a table of nodes with their state (connected, offline, not joined), the hosts that name them, the machine and the version" width="860">
  </picture>
  <br>
  <sub>The Nodes page on a hub, right after asking for a join command.</sub>
</p>

## Check hosts through a node

1. Install the plugins and scripts that the checks need on the node's
   machine. The node looks for them in its own `check_dirs` (set in its
   `watcher.toml`; by default `checks` and the usual plugin directories)
   and in `PATH`. [Built-in checks](../objects/check.md#built-in-checks)
   need nothing.
2. On the hub, name the node on each host with
   [`node`](../objects/host.md):

   ```toml
   [[host]]
   name = "branch-router"
   address = "192.0.2.1"
   node = "branch-office"
   ```

   `address` is the address as seen from the node.
3. Open the host in the web UI. After the first run, its services show
   results. If one is UNKNOWN because a command was not found, the plugin
   is missing on the node's machine.

Good to know:

- **The hub never steps in.** A host whose node has not joined or is not
  connected is not checked by the hub.
- **Passive services** stay on the hub. Send their results to the hub's API
  as usual, also while the node is offline.
- **Re-Check Now** and test runs happen on the node, so it has to be
  connected. **Disable Active Checks** and the switch for all checks also
  work for nodes; an offline node gets the change when it is back.
- **[Proxmox VE](proxmox.md):** the node of a Proxmox VE host also looks for
  its VMs and containers, and those you accept get the same node.

A name that hosts use shows up on the Nodes page even before the node is
added, as NOT JOINED, with a **Join Command** button.

Hosts without `node` are checked by the hub itself. Their node is called
`local`: `node = "local"` on a host means the same as no `node`, and
selectors like `hosts = { node = "local" }` in [notify rules](../objects/notify.md)
match them.

## While the connection is down

The node goes on checking with the last checks it got, also after a
restart. It keeps the results on disk, up to 1 GiB; when that is full, the
oldest are dropped. When the hub is back, the node sends them, and they
fill the gap in graphs and history.

Until then, the hub shows the last state it knows, and **you are not told
about new problems that the node finds**. The Nodes page shows the node as
OFFLINE. Afterwards you are notified about what is wrong now: a problem
that came and went during the outage only shows in the history.

If the hub or the node is killed at the wrong moment, for example by a
power cut, a notification can come twice. Results are never stored twice.

The times of results come from the node's clock, so keep it in sync (NTP).

## Secrets on nodes

Checks [over SSH](ssh.md) and for [Proxmox VE](proxmox.md) need a key,
password or API token. You store them on the hub as usual, and there is
nothing to set up on the node.

- The hub sends a node only the secrets that its own hosts use, over the
  encrypted connection. A changed secret arrives at once from the web UI or
  API, and within a minute from the command line.
- The node keeps them encrypted in `data_dir/node/vault.pb`, so these checks
  also run while the hub is away. The key is in `data_dir/node/secret.key`
  on the same machine: anyone who controls the machine can read them.
- Each node has its own [SSH host keys](ssh.md#host-keys). When a host's key
  changes, you accept it on the hub, under Configuration → Secrets.

## The Nodes page

| Column | Shows |
|---|---|
| State | CONNECTED, OFFLINE (joined, not connected now), or NOT JOINED. |
| Since | How long the node has been connected; when it was last seen; or until when its join token works. |
| Hosts | Hosts in the configuration with this node. |
| Machine | The host name of the node's machine and the address it connected from. |
| Version | The node's Watcher version. |

Everyone who is logged in can see the page. Adding and removing nodes is
for admins.

## Join again

A reinstalled machine, or a node that lost its `data_dir`, joins again
with a new token: **New Join Command** on the Nodes page, or
`watcher node token <name>`. The old certificate keeps working until the
node has joined with the new one; then the hub ends the old connection.

A node that is running picks up the new certificate by itself on its next
connection: there is no need to restart it.

## Remove a node

**Remove** on the Nodes page, or `watcher node remove <name>`. The node's
certificate and its join token stop working at once, and the hub ends its
connection: right away from the web UI, within a minute from the command
line. The node keeps trying and logs why it is refused:

```
WARN the hub refused this node: this node's certificate is no longer valid: …
```

Hosts that name the node keep the name, and are no longer checked until the
node joins again or you change them.

The node's machine keeps its files, and goes on checking until you stop
Watcher there. Stop it and delete `data_dir/node/`. If you no longer control
the machine, replace the secrets its hosts used: a new key or password on
the hosts, a new token in Proxmox VE.

## When something goes wrong

| Message | Meaning |
|---|---|
| `the join token is unknown, used or expired` | Each token works once and for 24 hours. Get a new one on the hub. |
| `the hub's certificate is not from the CA the join token names` | The address leads to another server, or the token was cut short when copying. |
| `cannot connect to the hub at …: Connection refused` | Nothing listens there: check `[hub] listen` on the hub, the port and the firewall. |
| `this machine has not joined a hub yet` | Run `watcher node join` first, with the same `watcher.toml`. |
| `node … is not connected` | On Re-Check Now, a test run or discovery: the node is offline. Check that Watcher runs there, and its log. |
| `secret "…": the hub hasn't sent it to this node yet` | The node hasn't been connected since the check was added or changed. |
| `this node's Watcher version can't run this check` | The hub is newer than the node: update Watcher on the node's machine. |
| `role = "hub" needs a database` | Add `[database]` to the hub's `watcher.toml`. |

The hub logs every join, connection and refusal.
