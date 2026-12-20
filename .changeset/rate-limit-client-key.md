---
"@omnidotdev/lattice": patch
---

Rate limiting now gives each client its own limit behind a reverse proxy, set with the new `server.client_ip.trusted_hops` option.
