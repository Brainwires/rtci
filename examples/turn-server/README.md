# turn-server

A TURN server (RFC 8656) on UDP and TCP, built on `rtci_turn::server`. It hands clients a
relayed address, relays their traffic to the peers they give permissions for, and refuses
to relay into private and special-purpose networks. [docs/turn-server.md](../../docs/turn-server.md)
covers deploying it, the hardening defaults and the mapping from coturn's options.

## Run it

With REST credentials (coturn's `use-auth-secret`), the secret read from a file:

```sh
printf '%s' 'a long random secret' > /etc/rtci-turn/secret && chmod 600 /etc/rtci-turn/secret
cargo run --release --example turn-server -- \
    --listening-ip 203.0.113.10 --realm example.org \
    --use-auth-secret --static-auth-secret-file /etc/rtci-turn/secret
```

or with a configuration file of coturn's `name=value` lines:

```sh
cargo run --release --example turn-server -- --config /etc/rtci-turn/turnserver.conf
```

```text
[INFO  turn_server] relaying from 203.0.113.10 (handed out as 203.0.113.10)
[INFO  turn_server] TURN over UDP on 203.0.113.10:3478
[INFO  turn_server] TURN over TCP on 203.0.113.10:3478
[INFO  turn_server] realm "example.org"; 0 users, REST secret set; quotas: user 0, total 0; max-bps 0
```

Then give clients `turn:turn.example.org:3478` (UDP) and `turn:turn.example.org:3478?transport=tcp`
with a username and password from your rendezvous service. The host needs UDP and TCP 3478 and
the relay port range (UDP 49152-65535 by default) open inbound.

## Options

Every option is coturn's name, given as `--name value`, `--name=value` or a `name=value` line
of the `--config` file; the command line is read after the file and wins.

| Option | Default | Meaning |
|---|---|---|
| `listening-ip` | `0.0.0.0` | an address to listen on (repeat for more) |
| `listening-port` | 3478 | the port of every listener |
| `no-udp`, `no-tcp` | | no UDP, or no TCP, listeners |
| `relay-ip` | the first specific `listening-ip` of the family | the address relay sockets are bound to (one per family) |
| `external-ip` | | `PUBLIC` or `PUBLIC/PRIVATE`: the address handed out for a relay address behind a 1:1 NAT |
| `min-port`, `max-port` | 49152, 65535 | the relay port range |
| `realm` | `rtci` | the realm of the long-term credentials |
| `user` | | `name:password`, or `name:0x<key>` with the key from `turnadmin -k` (repeat for more) |
| `use-auth-secret` | | accept REST credentials signed with the static secret |
| `static-auth-secret-file` | | the secret, from a file (surrounding whitespace trimmed) |
| `static-auth-secret` | | the secret inline (prefer the file or `RTCI_TURN_STATIC_AUTH_SECRET`) |
| `rest-api-separator` | `:` | the separator in `<expiry>:<id>` usernames |
| `user-quota`, `total-quota` | 0 (none) | allocations per user, and in all |
| `max-bps` | 0 (none) | bytes a second per allocation, each direction |
| `max-allocate-lifetime` | 3600 | the longest allocation lifetime, in seconds |
| `permission-lifetime`, `channel-lifetime` | 300, 600 | seconds |
| `stale-nonce` | 600 | seconds a nonce is accepted |
| `max-permissions` | 1024 | permissions per allocation |
| `denied-peer-ip`, `allowed-peer-ip` | the default policy | a CIDR range, an address or coturn's `first-last` (repeat for more) |
| `allow-loopback-peers` | | allow 127.0.0.0/8 and ::1 (tests only) |
| `no-software-attribute` / `software` | `rtci` | the SOFTWARE attribute of responses |
| `max-connections`, `idle-timeout` | 4096, 600 | open TCP connections, and seconds one may stay idle |
| `metrics-interval` | 60 | seconds between metrics lines in the log |

coturn options that describe what this server always does (`lt-cred-mech`, `fingerprint`,
`no-multicast-peers`, `no-loopback-peers`, `no-tcp-relay`, `no-cli`, `no-tls`, `no-dtls`, ...)
are accepted and change nothing; other unknown options are logged and ignored.

The secret is taken, last one winning, from `RTCI_TURN_STATIC_AUTH_SECRET`, then the file's and
the command line's `static-auth-secret` / `static-auth-secret-file` in order. It is never
logged.

## Not yet

TLS and DTLS listeners, RFC 6062 TCP relaying (`REQUESTED-TRANSPORT` TCP is answered 442),
dual-stack allocations (`ADDITIONAL-ADDRESS-FAMILY` is ignored), `EVEN-PORT` and reservations
(answered 420), USERHASH and the SHA-256 password algorithm. Tracked in
[#117](https://github.com/Brainwires/rtci/issues/117).
