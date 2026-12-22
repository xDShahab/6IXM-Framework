# Deploying a 6M server

`vice-server` is a single static-ish Rust binary with no database or external
config file: everything is command-line flags. Pick one of the options below.

## Flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--bind <ADDR>` | `0.0.0.0:7777` | UDP listen address |
| `--tick-hz <N>` | `20` | Snapshots per second |
| `--cull-radius <M>` | `150` | Player visibility radius in metres |
| `--max-players <N>` | `64` | Player cap |
| `--resources <DIR>` | off | Folder with `fxmanifest.lua` resource dirs |
| `--protect-state <KEYS>` | none | Comma-separated statebag keys clients may not write (`role`, `money*`; `_`-prefixed keys are always protected) |
| `--quiet` | off | Do not log joins/leaves |

With `--resources`, the console (stdin) accepts `start <name>`,
`stop <name>`, `restart <name>` and `help`.

Clients connect to the server's public UDP address (`VICERP_SERVER=host:port`)
— forward 7777/udp if the server runs on a VPS/NAT network.

## Docker

From the repository root:

```sh
docker build -f deploy/Dockerfile -t vicenet-server .
docker run -d --name vicenet -p 7777:7777/udp -i vicenet-server
```

The image ships the example resources from `examples/resources` (chat + rp)
and protects the RP state keys. Attach to the console for live resource
control:

```sh
docker attach vicenet     # then: restart rp
```

## Docker Compose

```sh
mkdir -p deploy/resources
cp -r examples/resources/* deploy/resources/
docker compose -f deploy/docker-compose.yml up -d --build
```

`deploy/resources` is bind-mounted into the container, so edits there are
picked up by `restart <resource>` (or `docker restart vicenet`). The `rp`
example writes profiles to `resources/rp/data/profiles.txt` inside the mount.

## systemd (Linux VPS)

```sh
cargo build --release -p vice-net-server
sudo useradd --system --home-dir /opt/vicenet --shell /usr/sbin/nologin vicenet
sudo install -d -o vicenet -g vicenet /opt/vicenet
sudo install -m 755 target/release/vice-server /opt/vicenet/vice-server
sudo cp -r examples/resources /opt/vicenet/resources
sudo chown -R vicenet:vicenet /opt/vicenet
sudo cp deploy/vice-server.service /etc/systemd/system/vice-server.service
sudo systemctl daemon-reload
sudo systemctl enable --now vice-server
journalctl -u vicenet -f     # logs
```

## Pterodactyl / Pelican

Import `deploy/pterodactyl-egg.json` in the panel (Admin → Nests → Import
Egg), set `EGG_DOWNLOAD_URL` in the egg's install script to a release archive
containing the Linux `vice-server` binary, and create a server with the egg.
The startup command uses `{{SERVER_PORT}}` for `--bind` and exposes
`MAX_PLAYERS`, `TICK_HZ`, `CULL_RADIUS` and `PROTECT_STATE` as editable
variables.

## Notes

- Protect gameplay state keys (`--protect-state job,cash,bank,inventory` for
  the RP example). Clients can otherwise write their own player statebag.
- A client is refused when the server is full; the server drops players that
  stop answering (3s timeout in the client reconnects automatically).
- Players run the launcher (`vice-launcher`) pointing at this server; they do
  not need access to the server's resource folder.
