# SRTLA Sender (Rust)

[![CI](https://github.com/irlserver/srtla_send/actions/workflows/ci.yml/badge.svg)](https://github.com/irlserver/srtla_send/actions/workflows/ci.yml)
[![Build Debian Packages](https://github.com/irlserver/srtla_send/actions/workflows/build.yml/badge.svg)](https://github.com/irlserver/srtla_send/actions/workflows/build.yml)

A Rust implementation of the SRTLA bonding sender. SRTLA is a SRT transport proxy with link aggregation for connection bonding that can transport [SRT](https://github.com/Haivision/srt/) traffic over multiple network links for capacity aggregation and redundancy. Traffic is balanced dynamically, depending on the network conditions. The intended application is bonding mobile modems for live streaming.

This application is experimental. Be prepared to troubleshoot it and experiment with various settings for your needs.

## Credits & Acknowledgments

This Rust implementation builds upon several open source projects and ideas:

- **[Moblin](https://github.com/eerimoq/moblin)** - Inspired by ideas and algorithms
- **[Original SRTLA](https://github.com/BELABOX/srtla)** - The foundational SRTLA protocol and reference implementation by Belabox

## Features

### Core SRTLA Functionality

- Multi-uplink bonding using a list of local source IPs
- Registration flow (REG1/REG2/REG3) with ID propagation
- SRT ACK and NAK handling (with correct NAK attribution to sending uplink)
- Dynamic path selection with automatic load distribution across all connections
- Keepalives with RTT measurement and time-based window recovery
- Live IP list reload on Unix via SIGHUP, and on every platform through an in-process channel for embedding hosts
- Runtime configuration via stdin or Unix socket (no restart required)

### Scheduling Modes

The sender supports two mutually exclusive scheduling modes:

#### Enhanced Mode (Default)

- **Exponential NAK Decay**: Smooth recovery from packet loss over ~8 seconds
- **NAK Burst Detection**: Extra penalties for connections experiencing severe packet loss (≥5 NAKs)
- **RTT-Aware Selection**: Small bonus (3% max) for lower-latency connections
- **Quality Scoring**: Automatic preference for higher-quality connections
- **Score Hysteresis**: 10% threshold prevents noise-driven flip-flopping while maintaining natural load distribution

#### Classic Mode

- Exact match to original `srtla_send.c` implementation
- Pure capacity-based selection without quality awareness
- Enable via `--mode classic`

### Stalled-Link Deselect (On by Default)

- **What it does**: Temporarily excludes a link that is producing no fresh delivery proof (no SRTLA ACK on that link and no keepalive round-trip within the staleness window) while it owes some: either a large in-flight backlog, or 50 payload packets sent since its last proof. The second condition catches a path that dies while its link stays associated, where NAKs and cumulative SRT ACKs arriving over the healthy links keep draining the dead link's backlog. For that condition the staleness window is at least 1.5 s, one keepalive period plus half of one, so a single late keepalive echo is not taken for a dead path. A link that has received nothing at all while owing either is pulled at once, after twice its smoothed RTT (at least 250 ms, at most the staleness window), and released as soon as anything arrives on it. A link whose uplink alone has failed never goes quiet, because the receiver sends its SRT ACKs and NAKs on every link; it is pulled the same way once it has been sent 30 payload packets (three receiver ACK intervals) since its last delivery proof and the last of them is older than its smoothed RTT plus four times its RTT jitter (at least 150 ms, at most the staleness window). That pull ends with the next delivery proof, and while it lasts the link gets a probe copy of every 10th routed packet so a link pulled by mistake is back within a fraction of a second. The link is only excluded while a healthier link can carry the traffic.
- **Independent liveness signal**: The staleness clock is stamped only on delivery proof (an SRTLA ACK on that link or a keepalive echo), never on other inbound bytes. Any inbound packet only ends a silence pull that engaged on total silence. A path that loses payload but still answers keepalives therefore keeps fresh proof; see the limits below.
- **Self-recovering**: While deselected, a link carries keepalives plus a sparse duplicate-packet probe (one copy of every 100th routed data packet). It rejoins after it has held fresh delivery proof for the rejoin dwell, which is twice the effective staleness window. If a rejoin does not hold, the next dwell doubles, up to 16 times the base dwell. Dead links are still pruned by the normal 5 second connection timeout (`--conn-timeout-ms`).
- **Limits**: A path that drops payload but still answers keepalives (an MTU black hole, a policer) is not caught, because every echo is fresh proof. A dead link that carries only a packet every few seconds takes a long time to owe 50 packets; by then the scheduler has usually moved off it anyway.
- **Selection penalty only**: It never affects timeouts, re-registration, or connection liveness. It is a routing decision, nothing more.
- **Disable via**: `--no-stall-deselect`, or the `set_stall_deselect` JSON-RPC method. `--stall-min-in-flight` tunes the backlog condition only. `--stall-ack-stale-ms` caps the staleness window both conditions use: the 50-packet condition waits for the larger of that window and 1.5 s, so a ceiling above 1.5 s can lengthen it on a link with a long RTT or no RTT baseline yet. The 50-packet count and the 1.5 s floor are fixed.
- **Use Case**: Satellite links (Starlink) during obstructions or handovers, where a link keeps a backlog but briefly stops delivering.

## Assumptions and Prerequisites

This tool assumes that data is streamed from a SRT _sender_ in _caller_ mode to a SRT _receiver_ in _listener_ mode. To get any benefit over using SRT directly, the _sender_ should have 2 or more network links to the SRT listener (in the typical application, these would be internet-connected 4G modems). The sender needs to have [source routing](https://tldp.org/HOWTO/Adv-Routing-HOWTO/lartc.rpdb.simple.html) configured, as srtla uses `bind()` to map UDP sockets to a given connection.

## Install

Each [release](https://github.com/irlserver/srtla_send/releases) ships a `.deb` for `amd64` and `arm64`. It runs on any Linux distribution with glibc 2.27 or newer (Ubuntu 18.04, Debian 10 and later):

```bash
sudo dpkg -i srtla_*_arm64.deb
```

On other platforms, build from source.

## Requirements

- Rust and Cargo. `rust-toolchain.toml` pins the stable toolchain, and rustup installs it on the first `cargo` command. The minimum supported version is the `rust-version` in `Cargo.toml`.
- Rust nightly, only to format code: `rustfmt.toml` uses unstable options.
- Unix (Linux/macOS) or Windows
  - Note: SIGHUP-based IP reload is Unix-only; Windows runs without that arm

## Build

```bash
cd srtla_send
cargo build --release
# binary at target/release/srtla_send
```

## Testing

The project includes test suites covering unit tests, integration tests, and end-to-end tests.

### Run Tests Locally

The `xlint` and `xtest` aliases in `.cargo/config.toml` run the same commands as CI, across every crate in the workspace.

```bash
# Run all tests in the workspace, as CI does
cargo xtest

# Run clippy, as CI does
cargo xlint

# Run a specific test
cargo test test_connection_score

# Format code (nightly)
cargo +nightly fmt --all
```

### CI/CD

GitHub Actions runs on every push and pull request:

- Formatting, clippy and a spell check
- Tests on Linux, Windows and macOS, plus Rust beta and a build on the minimum supported Rust version
- Miri over the unsafe batch-receive code
- Supply chain checks with cargo-deny
- The release debs, built against glibc 2.27

Pushing a `vX.Y.Z` tag creates a draft release. See [RELEASING.md](RELEASING.md).

## Usage

```bash
srtla_send [OPTIONS] SRT_LISTEN_PORT SRTLA_HOST SRTLA_PORT BIND_IPS_FILE
```

### Required Arguments

- `SRT_LISTEN_PORT`: UDP port on which to receive SRT packets locally
- `SRTLA_HOST`: hostname or IP of the SRTLA receiver (e.g., srtla_rec)
- `SRTLA_PORT`: UDP port of the SRTLA receiver
- `BIND_IPS_FILE`: path to a file with newline-separated local source IPs (uplinks). Each line is `<ip>[ <weight>]`: the optional
  weight (integer 1..10, default 1) is a link priority in the style of Moblin's
  "connection priorities". Weights are normalised so the lowest link is 1; in
  both modes a link's score is multiplied by its weight while its window is
  above 20 000, the multiplier fades linearly to 1 between 20 000 and 10 000,
  and is ignored below. In enhanced mode a full link still overflows onto the
  others, whatever their weight. Exported per link as
  `srtla_send_link_weight`.

### Options

- `--mode <MODE>`: Scheduling mode: `classic`, `enhanced` (default)
- `--no-quality`: Disable quality scoring (enhanced only)
- `--no-stall-deselect`: Disable the stalled-link deselect guard (on by default). The guard skips a link whose in-flight backlog is high, or that was handed 50 payload packets since its last proof, while its last delivery proof (an SRTLA ACK on that link or a keepalive round-trip) has gone stale, provided a healthier link can carry the traffic. While deselected the link carries keepalives and a sparse duplicate-packet probe, and it rejoins after sustained delivery proof. This mainly helps satellite links (Starlink obstructions and handovers) that keep a large backlog while briefly delivering nothing.
- `--stall-min-in-flight <N>`: In-flight backlog (packets) at or above which a link becomes a stall candidate (default 32). A link that was handed 50 payload packets since its last delivery proof is a candidate whatever its backlog.
- `--stall-ack-stale-ms <MS>`: Ceiling in milliseconds on the delivery-proof staleness window. The effective window is 4x the link's smoothed RTT, floored at 1000 ms and capped at this value. A link without an RTT baseline uses this value directly (default 3000). The 50-packet condition waits for the larger of this effective window and 1.5 s.
- `--conn-timeout-ms <MS>`: Per-link liveness timeout. Silence past this tears the link down and re-registers it (default 5000, clamped to 1000..=60000, also settable at runtime with `set_conn_timeout`). Before that, a link that has been silent for about 1.5 s re-sends its registration on the same socket every second, so a link that only got a new outside address from a carrier NAT is back before SRT ends the session. It also makes the sender ask for a new group within about two seconds when the receiver has restarted. A timed-out link that was registered before makes its first 4 reconnect attempts 1 s apart, so a short modem or tether blip re-registers before SRT's 5 s peer-idle timeout ends the session. After that it retries every 5 s until it registers again.
- `--no-rehome`: Disable whole-bond re-home (on by default). When every uplink has been down for longer than the all-links-failed window *and* the receiver hostname no longer resolves to the address the bond is pinned to, the sender moves every uplink together to the newly-resolved address in its own address family and re-registers from scratch over the ordinary REG1/REG2/REG3 flow. It is deliberately conservative: a bond with any live uplink is never touched, a merely reordered DNS answer is not a move, a failed lookup is not a move, and at most one migration is attempted per minute. The exception is an address that has never answered, for example because DNS lists a dead one first: the sender then tries the next address of the hostname about every 10 seconds until one answers. Pass this to keep the old behaviour of staying on the cached address until the process is restarted.
- `--config <PATH>`: Path to a TOML config file, read once at startup. Each key is the long flag name with underscores (for example `stall_ack_stale_ms = 2000`), and a flag given on the command line wins over the file. The supported keys are `mode`, `no_quality`, `no_stall_deselect`, `stall_min_in_flight`, `stall_ack_stale_ms`, `conn_timeout_ms`, `no_rehome` and `listen_addr`. An unknown key or a file that fails to parse stops startup.
- `--control-socket <PATH>`: Unix domain socket path for remote control (e.g., `$XDG_RUNTIME_DIR/srtla.sock`)
- `--listen-addr <IP>`: Address the local SRT listener binds. The default `::` accepts the encoder on any interface. Use `127.0.0.1` when the encoder runs on the same device. Once an encoder is adopted, packets from any other source are dropped until a new source opens a new SRT session.
- `--priority-bind <ADDR:PORT>`: UDP sidecar address for encoder keyframe priority hints
- `--metrics-bind <ADDR:PORT>`: Expose a Prometheus scrape endpoint at `/metrics`
- `-v, --version`: Print version and exit (see [Version output](#version-output))

### Version output

`srtla_send -v` prints the crate version, an optional git build-metadata parenthetical, and the package name:

```bash
$ ./target/release/srtla_send -v
4.1.0 (main@974c8b9) [srtla_send]
```

The parenthetical is emitted only when the build could resolve a commit. Building outside a git checkout (an exported source tarball, a container that copies only `src/`, a vendored crate) is a normal build with nothing to name, so the metadata is omitted entirely rather than filled with a placeholder:

```bash
$ ./target/release/srtla_send -v
4.1.0 [srtla_send]
```

A tag build (detached HEAD) reports the bare hash, `4.1.0 (974c8b9) [srtla_send]`, and a build from a modified working tree suffixes the hash with `-dirty`.

## Example Usage

Let's assume that the receiver has IP address 10.0.0.1 and the sender has 2 (unreliable) modems with IP addresses 192.168.0.2 and 192.168.1.2 respectively, which can reach the receiver. We'll set up the srtla sender to forward SRT traffic from port 6000 to the receiver's srtla service on port 5000.

### Sender Setup

```bash
echo 192.168.0.2 > /tmp/srtla_ips
echo 192.168.1.2 >> /tmp/srtla_ips
./target/release/srtla_send 6000 10.0.0.1 5000 /tmp/srtla_ips
```

With `srtla_send` running on the sender, SRT-enabled applications should stream to port `6000` on the sender and this data will be forwarded through srtla to the receiver.

### Additional Examples

**With logging and Unix socket control:**

```bash
RUST_LOG=info ./target/release/srtla_send --control-socket $XDG_RUNTIME_DIR/srtla.sock 6000 rec.example.com 5000 ./uplinks.txt
```

**With classic mode:**

```bash
./target/release/srtla_send --mode classic 6000 rec.example.com 5000 ./uplinks.txt
```

**With quality scoring disabled:**

```bash
./target/release/srtla_send --no-quality 6000 rec.example.com 5000 ./uplinks.txt
```

Sample `uplinks.txt`:

```text
192.0.2.10
198.51.100.23
203.0.113.5
```

## Logging

This tool uses `tracing` with `EnvFilter`.

- Control verbosity with `RUST_LOG` (e.g., `RUST_LOG=info`, `RUST_LOG=debug`).
- Example:

```bash
RUST_LOG=info,hyper=off ./target/release/srtla_send 6000 host 5000 ./uplinks.txt
```

## Runtime Configuration

The sender supports dynamic runtime configuration changes through two methods:

### Method 1: Standard Input (stdin)

Type commands directly into the running process and press Enter.

### Method 2: Unix Domain Socket (Unix only)

Use the `--control-socket` option to enable remote control via Unix socket. The wire format is JSON-RPC 2.0, one request per line. Full method reference lives at [docs/CONTROL_PROTOCOL.md](docs/CONTROL_PROTOCOL.md).

```bash
# Start with Unix socket control
./target/release/srtla_send --control-socket $XDG_RUNTIME_DIR/srtla.sock 6000 10.0.0.1 5000 /tmp/srtla_ips

# Fetch current status
echo '{"jsonrpc":"2.0","id":1,"method":"get_status"}' \
    | socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/srtla.sock

# Switch scheduler mode
echo '{"jsonrpc":"2.0","id":1,"method":"set_mode","params":{"mode":"classic"}}' \
    | socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/srtla.sock
```

### Available Methods

- `set_mode { "mode": "classic"|"enhanced" }`
- `set_quality { "enabled": bool }`
- `set_stall_deselect { "enabled": bool }`
- `set_conn_timeout { "ms": u64 }` returns the applied value, clamped to 1000..=60000
- `get_status` returns the full config snapshot and priority-sidecar counters
- `get_stats` returns per-link telemetry JSON
- `subscribe` / `unsubscribe` to a topic (`stats` or `priority.window`) for streamed updates

Keyframe priority hints travel on a dedicated UDP sidecar, not the control socket. See [docs/KEYFRAME_PRIORITY.md](docs/KEYFRAME_PRIORITY.md).

## Prometheus `/metrics`

Pass `--metrics-bind ADDR:PORT` to expose a Prometheus scrape endpoint at `/metrics`. No additional deps — hand-rolled over `tokio::net::TcpListener`. Serves `GET /metrics` and `GET /` with text format (version 0.0.4); anything else returns 404. Example:

```
srtla_send --metrics-bind 127.0.0.1:9099 \
           --priority-bind 127.0.0.1:7000 \
           --control-socket $XDG_RUNTIME_DIR/srtla.sock \
           6000 rec.example.com 5000 /tmp/uplinks
```

```
curl -s 127.0.0.1:9099/metrics
```

Exposed series include `srtla_send_link_up`, `srtla_send_link_rtt_ms`, `srtla_send_link_window`, `srtla_send_link_in_flight`, `srtla_send_link_nak_total`, `srtla_send_link_bitrate_bytes_per_second`, `srtla_send_link_quality_multiplier`, `srtla_send_link_data_packets_queued_total` and `srtla_send_link_srtla_ack_entries_total` (see "Arrival reports per link" in `docs/CONTROL_PROTOCOL.md`), plus aggregate `srtla_send_active_links`, `srtla_send_total_window`, `srtla_send_critical_windows_total`, and the current `srtla_send_mode` as a numeric gauge.

### Connection Selection Algorithm Details

**Classic Mode**: Matches the original srtla_send logic without any enhancements.

**Enhanced Mode** (default): Quality-based scoring that punishes connections with recent NAKs. More recent NAKs mean more punishment. Additional 30% penalty (0.7x multiplier) for NAK bursts (≥5 NAKs in short time).

## IP List Reload (Unix only)

Send SIGHUP to trigger an IP list reload without restarting:

```bash
kill -HUP <pid_of_srtla_send>
```

On Windows this arm is disabled; restart the process after editing the IP list.

### In-process reload (library hosts)

An app that runs the sender inside its own process (Android, iOS, macOS, Linux or Windows) cannot use SIGHUP, which would reach the whole app. It calls `sender::run_sender_with_uplink_reload` with a `tokio::sync::watch::Receiver<Vec<IpAddr>>` instead. A non-empty list in the channel at startup is the initial uplink set. Each later `send` replaces the uplinks in place, the same way a SIGHUP reload does: the SRTLA group and the SRT session stay up, and only the added or removed uplinks change. An empty list is refused. To give links a priority, use a `watch::Receiver<Vec<(IpAddr, u8)>>`: the second value is the same weight (1 to 10) as in the ips file, and a new list may change only the weights. `run_sender_with_config` is the same call without a channel.

```rust
let (uplinks_tx, uplinks_rx) = tokio::sync::watch::channel(vec![wifi_ip, cell_ip]);
// spawn run_sender_with_uplink_reload(..., binder, Some(uplinks_rx))
uplinks_tx.send(vec![cell_ip])?; // wifi dropped, stream keeps running
```

## How It Works

The core idea is that srtla keeps track of the number of packets in flight (sent but unacknowledged) for each link, together with a dynamic window size that tracks the capacity of each link - similarly to TCP congestion control. These are used together to balance the traffic through each link proportionally to its capacity. However, note that no congestion control is applied.

### srtla v2 Improvements

The main improvement in srtla v2 is that it supports multiple _srtla senders_ connecting to a single _srtla receiver_ by establishing _connection groups_. To support this feature, a 2-phase connection registration process is used:

Normal registration:

- Sender (conn 0): `SRTLA_REG1(sender_id = SRTLA_ID_LEN bytes sender-generated random id)`
- Receiver: `SRTLA_REG2(full_id = sender_id with the last SRTLA_ID_LEN/2 bytes replaced with receiver-generated values)`
- Sender (conn 0): `SRTLA_REG2(full_id)`
- Receiver: `SRTLA_REG3`
- [...]
- Sender (conn n): `SRTLA_REG2(full_id)`
- Receiver: `SRTLA_REG3`

### Implementation Details

- For each IP in `BIND_IPS_FILE`, the sender binds a UDP socket and connects to `SRTLA_HOST:SRTLA_PORT`.
- Incoming SRT UDP packets are read on `SRT_LISTEN_PORT` and forwarded over the currently selected uplink based on the score `window / (in_flight + 1)`.
- ACKs are applied to all uplinks to reduce in-flight counts; NAKs are attributed to the uplink that originally sent the sequence (tracked), falling back to the receiver uplink if unknown.
- **Burst NAK Detection**: The system tracks NAK bursts (multiple NAKs within 1 second) per connection. When quality scoring is enabled, connections with recent NAK bursts (≥5 NAKs in burst, within last 3 seconds) receive an additional 0.7x multiplier (30% reduction) to their quality score, helping avoid connections experiencing packet loss issues.
- Keepalives are sent when idle, and periodically for RTT measurement; the RTT is smoothed. Window recovery is conservative and time-based when there are no recent NAKs.

## Notes

- Ensure your system has the specified local source IPs configured and routable.
- The local SRT producer (e.g., `srt-live-transmit`) should send to `udp://127.0.0.1:SRT_LISTEN_PORT`.
- The SRTLA receiver must understand the SRTLA protocol (REG1/2/3, ACK, NAK, KEEPALIVE).
- The sender **should** implement congestion control using adaptive bitrate based on the SRT `SRTO_SNDDATA` size or on the measured `RTT`. Due to reordering, these values may be slightly higher during uncongested operation over srtla compared to direct SRT operation over one of the same network links.

## License

This Rust implementation is licensed under the MIT License. See the [LICENSE](./LICENSE) file for full details.

## Expected Behavior

### Load Distribution

With properly configured connections, you should observe:

**All connections active**: Traffic should appear on all uplinks (e.g., if you have 4 uplinks, all 4 should show active bitrate)

**Proportional distribution**:

- With equal connections: roughly equal traffic distribution (e.g., 25% each with 4 uplinks)
- With varying quality (enhanced mode): better connections get more traffic, degraded connections get less
- With varying capacity: connections with larger windows get proportionally more traffic

**Dynamic adaptation (enhanced mode)**:

- Connections experiencing NAKs automatically receive less traffic
- Connections recover to full capacity within ~8 seconds after issues resolve
- System continuously rebalances based on current conditions

### Monitoring

**Status logs** (every 30 seconds) show:

- Total bitrate across all connections
- Individual connection status (active/timed out)
- Window sizes and in-flight packet counts
- RTT measurements and connection quality metrics
- Current mode and configuration

**Debug logs** (when `RUST_LOG=debug`) show:

- Per-packet connection selection decisions
- Quality multiplier calculations
- NAK burst detections and recovery
- Hysteresis decisions

### Troubleshooting

**If only some connections are used**:

1. Check for NAKs in logs - degraded connections naturally get less traffic in enhanced mode
2. Try classic mode via `set_mode { "mode": "classic" }` - disables quality awareness for pure capacity-based distribution
3. Temporarily disable quality scoring via `set_quality { "enabled": false }`
4. Verify all uplinks can reach the receiver (check for timeout messages)
5. Check RTT differences - high-RTT connections get slightly less traffic in enhanced mode (3% max difference)

**If throughput is lower than expected**:

1. Verify SRT is not limiting the bitrate (check encoder settings)
2. Check for high packet loss (NAKs) on connections - indicates network issues
3. Ensure sender has sufficient CPU and network capacity
4. Monitor SRT `SRTO_SNDDATA` buffer - if full, increase bitrate or improve connections
5. Check connection windows in status logs - low windows indicate capacity limits

**If connections are flip-flopping**:

1. This should be minimal with 10% hysteresis in enhanced mode
2. Check if scores are truly identical (look for hysteresis messages in debug logs)
3. Verify connections have stable quality (no intermittent NAKs)
4. Consider using classic mode for perfectly equal connections

## Performance Tuning

### Constants (Advanced)

If needed, these can be adjusted in `crates/srtla-core/src/selection/`:

**Enhanced Mode (`enhanced.rs`):**

- `SWITCH_THRESHOLD`: 1.10 (10% hysteresis) - increase for more stability, decrease for faster response

**Quality Scoring (`quality.rs`):**

- `STARTUP_GRACE_PERIOD_MS`: 30000ms (30 seconds) - grace period before quality penalties apply
- `PERFECT_CONNECTION_BONUS`: 1.1 (10% bonus) - bonus for connections with no NAKs
- `STARTUP_NAK_PENALTY`: 0.98 (2% penalty) - light penalty during grace period
- `HALF_LIFE_MS`: 2000ms (2 seconds) - NAK penalty decay speed
- `MAX_PENALTY`: 0.5 (50% penalty) - maximum initial penalty after NAK
- `NAK_BURST_THRESHOLD`: 5 NAKs - minimum burst size to trigger extra penalty
- `NAK_BURST_MAX_AGE_MS`: 3000ms (3 seconds) - max age for burst penalty
- `NAK_BURST_PENALTY`: 0.7 (30% reduction) - multiplier applied for bursts
- `RTT_BONUS_THRESHOLD_MS`: 200ms - RTT threshold for bonus calculation
- `MIN_RTT_MS`: 50ms - minimum RTT for calculation (prevents division issues)
- `MAX_RTT_BONUS`: 1.03 (3% max bonus) - maximum RTT bonus multiplier

### Runtime Optimization

For maximum throughput:

- Use enhanced mode (default) to automatically avoid degraded connections
- Ensure adequate SRT buffer size (`SRTO_SNDDATA`)
- Monitor for connection timeouts - these interrupt traffic flow
- Use `RUST_LOG=info` for minimal logging overhead (avoid debug in production)

For maximum stability:

- Use classic mode (`--mode classic`) for predictable, simple behavior
- Increase hysteresis threshold if experiencing unnecessary switching
