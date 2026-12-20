# Files

- [Local certificate authority and trust](certificate-authority.md) - The per-install, name-constrained root CA, how leaf certificates are minted and cached, where the CA lives and how the roaming-to-local migration works, and how trust and untrust use certutil.
- [Connection routing and TLS interception](connection-routing.md) - How the proxy accepts connections on 127.0.0.1:47380, serves the PAC script, chooses between passthrough and interception by host class and by which Discord channel owns the socket, and terminates and re-originates TLS.
- [Gateway WebSocket pipeline](gateway-pipeline.md) - How the proxy terminates Discord's gateway WebSocket and opens its own, mirrors the query string, handles zlib-stream and zstd-stream transports, runs dispatch events through plugins, splits events, handles sequence numbers, refuses early resumes and injects events of its own.
- [REST request pipeline](rest-pipeline.md)
