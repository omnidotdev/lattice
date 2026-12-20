<div align="center">
  <img src="./assets/logo.png" width="100" />

  <h1 align="center">Lattice</h1>

[Website](https://lattice.omni.dev) | [Docs](https://docs.omni.dev/products/lattice) | [Discord](https://discord.gg/omnidotdev) | [X](https://x.com/omnidotdev) | [Threads](https://www.threads.com/@omnidotdev)

</div>

**Lattice** is a Rust federation gateway that unifies your GraphQL, REST, and gRPC services into one graph and plans every query across them. Self-hostable and Apache-2.0.

Full documentation lives at [docs.omni.dev/products/lattice](https://docs.omni.dev/products/lattice).

## Features

- Federation v2 query planning and execution
- REST and gRPC source connectors (OpenAPI and protobuf descriptor ingestion)
- WebSocket subscriptions (`graphql-transport-ws` protocol)
- `@defer` incremental delivery
- JWT authentication with directive enforcement
- Entity and response caching, plus rate limiting (Valkey/Redis)
- Query depth, complexity, and alias limits
- Automatic Persisted Queries (APQ)
- Trusted documents (persisted operation allowlisting)
- WASI plugin system (Extism)
- Built-in GraphiQL playground
- `/health` liveness endpoint
- Prometheus metrics and OpenTelemetry tracing

## Quick Start

```bash
# Compose subgraph schemas
lattice compose --config lattice.yaml --output supergraph.graphql

# Validate configuration
lattice check --config lattice.yaml

# Start the gateway
lattice serve --config lattice.yaml
```

## Docker

```bash
docker run -v ./lattice.yaml:/etc/lattice/lattice.yaml \
  -v ./supergraph.graphql:/etc/lattice/supergraph.graphql \
  -p 4000:4000 \
  ghcr.io/omnidotdev/lattice
```

## Configuration

```yaml
server:
  listen: "0.0.0.0:4000"
  playground: true
  client_ip:
    trusted_hops: 1 # HTTP proxies in front of Lattice that set or append X-Forwarded-For

supergraph:
  path: ./supergraph.graphql

subgraphs:
  users:
    url: http://users:4001/graphql
  products:
    url: http://products:4002/graphql
```

`server.client_ip.trusted_hops` sets which `X-Forwarded-For` entry the rate limiter treats as the client, counting back from the connection Lattice receives: `1` is the right-most entry, and `0` ignores the header and uses the connecting address. Count only HTTP proxies that set or append `X-Forwarded-For`. A missing header or an entry that is not an IP address falls back to the connecting address. IPv6 clients are limited per /64.

When it is unset, Lattice trusts one hop for connections from a private, loopback, link-local or shared (100.64.0.0/10) address, or when it cannot see the connecting address, treats any other connecting address as the client, and logs a warning at startup. If a load balancer, NAT or Kubernetes Service hands Lattice a private source address, or clients share its network, set `server.client_ip.trusted_hops` explicitly (`0` when no such proxy exists), or clients can choose their own rate-limit key.

See the [configuration reference](https://docs.omni.dev/products/lattice/configuration) for auth, caching, rate limiting, persisted queries, telemetry, and plugin options.

## License

The code in this repository is licensed under Apache 2.0, &copy; [Omni LLC](https://omni.dev). See [LICENSE.md](LICENSE.md) for more information.
