# refract

[![uses nix](https://img.shields.io/badge/uses-nix-%237EBAE4)](https://nixos.org/)
![rust](https://img.shields.io/badge/Rust-1.95%2B-orange.svg)

`refract` is a small Linux multicast relay for Kubernetes nodes.

It receives IPv4 UDP multicast on one interface and re-emits it as multicast on another interface so pods can use normal `IP_ADD_MEMBERSHIP` socket joins on the bridge or CNI side.

It is intentionally simple:

- one worker thread per configured multicast binding
- blocking sockets, no async runtime
- structured stderr logs
- optional Prometheus endpoint, disabled unless configured

## What It Does

- Relays `group:port` multicast traffic from `in` to `out`
- Supports a raw mode with `port = 0` to preserve the original UDP destination port
- Waits for the outbound interface to appear for up to 120 seconds
- Exits non-zero if any worker cannot initialize after startup validation
- Validates that IGMP snooping is disabled on the outbound bridge before starting

## Requirements

- Linux
- IPv4 multicast
- Privileges required for socket setup:
  - `CAP_NET_ADMIN` for `SO_BINDTODEVICE`
  - `CAP_NET_RAW` for raw mode (`port = 0`)
- The outbound bridge must have IGMP snooping disabled

If an interface has more than one usable IPv4 address, you must set `in_ip` and/or `out_ip` explicitly.

## Configuration

Precedence is:

`CLI flags > environment variables > config file`

`--group` and `REFRACT_GROUPS` replace the group list from the config file, they do not merge with it.

### Config file

```toml
[relay]
in = "eth0"
out = "cni0"
buffer_size = 65535
ttl = 4
stats_interval = 60
# Required only when the interface has multiple usable IPv4 addresses.
# in_ip = "10.0.0.10"
# out_ip = "10.42.0.1"
# Leave unset to disable metrics.
# metrics_addr = ":9090"

[[group]]
addr = "239.31.19.201"
port = 9000

[[group]]
addr = "239.31.19.202"
port = 9000

[[group]]
addr = "239.100.1.1"
port = 0
```

### Environment variables

```bash
REFRACT_IN=eth0
REFRACT_IN_IP=10.0.0.10
REFRACT_OUT=cni0
REFRACT_OUT_IP=10.42.0.1
REFRACT_GROUPS=239.31.19.201:9000,239.31.19.202:9000
REFRACT_BUFFER_SIZE=65535
REFRACT_TTL=4
REFRACT_STATS_INTERVAL=60
REFRACT_METRICS_ADDR=:9090
```

### CLI

```bash
refract \
  --config /etc/refract/config.toml \
  --in eth0 \
  --out cni0 \
  --group 239.31.19.201:9000 \
  --group 239.31.19.202:9000 \
  --buffer-size 65535 \
  --ttl 4 \
  --stats-interval 60 \
  --metrics-addr :9090
```

### Validation rules

- `in` and `out` must both exist
- `in` and `out` must be different
- at least one group is required
- group addresses must be IPv4 multicast
- duplicate `group:port` entries are rejected
- `group:0` cannot overlap explicit `group:port` entries for the same group
- if an interface has zero usable IPv4 addresses, startup fails
- if an interface has multiple usable IPv4 addresses and no explicit override, startup fails

## Runtime Behavior

- `in` must be ready at startup or the process fails immediately
- `out` is retried every 2 seconds for up to 120 seconds
- after interface validation, worker startup is all-or-nothing
- `SIGINT` and `SIGTERM` trigger coordinated shutdown
- stats are emitted to stderr every `stats_interval` seconds
- setting `stats_interval = 0` disables periodic stats

### Raw mode

Set `port = 0` for a group to receive matching packets via an `AF_PACKET` raw socket and forward them using the packet's original UDP destination port.

Raw mode only parses the Ethernet, IPv4, and UDP headers needed for forwarding. There is no application-layer inspection.

## Logging And Metrics

Logs are written to stderr as structured key/value lines with RFC3339 UTC timestamps. Example:

```text
ts=2026-03-14T18:30:00Z level=INFO msg="resolved relay configuration" in_iface=eth0 in_ip=10.0.0.10 out_iface=cni0 out_ip=10.42.0.1 groups=239.31.19.201:9000,239.31.19.202:9000
ts=2026-03-14T18:31:00Z level=INFO msg="worker stats" event=stats group=239.31.19.201 port=9000 pkts=15234 bytes=12345678 errors=0
```

Metrics are always compiled in, but the HTTP listener is only started when `metrics_addr` is configured. When enabled, `GET /metrics` exposes:

- `refract_packets_relayed_total{group,port}`
- `refract_bytes_relayed_total{group,port}`
- `refract_errors_total{group,port}`
- `refract_up`

## Build And Test

With Cargo:

```bash
cargo build
cargo test
cargo clippy --all --benches --tests --examples --all-features -- -D warnings
```

Static build:

```bash
cargo zigbuild --release --target x86_64-unknown-linux-musl
```

If you are using the repo's Nix environment:

```bash
nix-shell default.nix
build_static
```

## Kubernetes

Example manifests live in:

- [k8s/configmap.yaml](k8s/configmap.yaml)
- [k8s/daemonset.yaml](k8s/daemonset.yaml)

The example `DaemonSet`:

- runs with `hostNetwork: true`
- mounts `/etc/refract/config.toml` from a `ConfigMap`
- uses an init container to disable IGMP snooping on the outbound bridge
- grants the main container `NET_RAW` and `NET_ADMIN`

Replace the placeholder interface names, image reference, and multicast groups with your node-specific values.

## Caveat Emptor

`refract` does not do any of the following:

- config hot reload
- cross-node relay coordination
- IGMP proxying or querier behavior
- TLS, auth, or access control for the metrics endpoint
- Windows support
