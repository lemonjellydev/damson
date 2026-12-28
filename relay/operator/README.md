# Run a volunteer relay

Damson uses relays for introductions and when a direct connection fails.
The desktop app never serves as a relay. The Rust library in this directory's
parent is the client connector. The server runs separately using
[Iroh Relay](https://github.com/n0-computer/iroh/tree/v1.7.0/iroh-relay).

## Offer capacity

Open a repository issue titled **Relay offer** with a service name, broad
region, available bandwidth, monthly transfer budget and maintenance plan.
Explain how to report problems and how long you retain operational data.
Keep addresses, credentials, personal contact details and logs out of the
issue. Wait for a maintainer to coordinate an interoperability check before
opening a public service.

Starting a relay does not add it to Damson. Clients use a reviewed list of
operators. Each operator number stays bound to the same operator so existing
invitations keep their meaning.

## Before hosting

- A public relay exposes its network address. Expect traffic costs, abuse
  and possible denial of service. A DNS name does not conceal the host.
- The operator can observe connection IPs, endpoint identifiers, timing and
  traffic volume. Damson encrypts conversations between peers. Relays cannot
  confirm delivery or store offline messages on behalf of a client.
- The configuration below accepts other compatible Iroh clients too. Set
  provider and host limits on total traffic, connection counts and connection
  attempts before exposing it. Reserve bandwidth for other services.
  The example limits incoming data per client to 2 MiB/s with a 4 MiB burst.
  Iroh Relay 1.7.0 [does not enforce its connection limit settings](https://github.com/n0-computer/iroh/blob/v1.7.0/iroh-relay/src/server.rs#L571).
- Use a dedicated, unprivileged service account. Keep request logs off,
  restrict access to operational data and plan certificate renewal, updates
  and a way to suspend service if costs or load exceed your limits.

## Configure the server

Use the [upstream server package](https://crates.io/crates/iroh-relay/1.7.0)
with the `server` feature. Check the version and applicable advisories
before deployment.

```sh
cargo install --locked --version '=1.7.0' --no-default-features \
  --features server,tls-aws-lc-rs --bin iroh-relay iroh-relay
iroh-relay --version
```

1. Choose a public DNS name with an IPv4 address. Provide a trusted TLS
   certificate for that name. Keep the certificate chain and key outside
   the source checkout. Limit key access to the service account.
2. In the service working directory, copy [the example](relay.toml.example)
   to `relay.toml`. Replace the example hostname in `relay_urls` with the
   public HTTPS name. Keep the trailing slash. The certificate and key
   paths are relative to the working directory.
3. Forward public TCP port 443 to TCP port 8443 on the relay without
   terminating TLS. Forward UDP port 7842 to the same port for QUIC address
   discovery. Keep the HTTP listener on loopback. Metrics are disabled.
4. Start the server from the service working directory. Check that the
   configuration exists first because the server can fall back to defaults
   when a file is missing.

```sh
test -s relay.toml && iroh-relay --config-path relay.toml
```

Restart the service after replacing a certificate in manual mode.

## Verify the relay

From another network, replace the example hostname and check the HTTPS
listener with certificate verification enabled.

```sh
curl --fail --show-error --max-time 10 https://relay.example.org/healthz
```

Expect HTTP 200, status `ok` and the installed version. This checks only
the HTTPS listener. Before listing a relay, the operator and maintainers
should also verify the following with disposable profiles.

- Establish a relay-only connection, verify both identities and exchange
  data in both directions. Confirm the selected route carried stream data.
- Confirm QUIC address discovery over UDP 7842. Check that an approved
  pair can communicate when direct traffic is unavailable.
- Repeat an introduction with the primary relay unavailable. Check that
  the backup is operated independently. Interrupt a conversation and check
  receipts after reconnection.

Report only the version, check results and broad region. Coordinate planned
downtime or retirement with maintainers before taking a listed relay offline.
