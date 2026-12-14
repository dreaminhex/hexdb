# What's New in HexDB 3.1.4: Sign-ins With the Visitor's Address

Source notes for a short HexDB Podcast episode on 3.1.4. This is a patch release: one bug fix, no data or configuration migration.

The thread: HexDB can show the location and network of sign-ins in the access log and daily security digest. That depends on knowing the address of the browser or client, not the address of the proxy in front of it. On Fly.io, HexDB was sometimes recording Fly's proxy network instead.

---

## The problem

- Daily digests could show sign-ins from Amazon or another Fly network even though the visitors came from elsewhere.
- The access log also had the proxy address where it should have had the original visitor address.
- This did not happen everywhere: HexDB already handled explicitly configured trusted proxies with `X-Forwarded-For`. The missing case was Fly.io's own edge header.

---

## The fix

- When HexDB is running in a Fly machine/app environment, it now trusts Fly Proxy's `Fly-Client-IP` header.
- The header is only used while HexDB is actually running on Fly. It is not accepted as a general override from other deployments or arbitrary callers.
- Valid addresses pass through the existing geo-IP lookup, so the access log and daily digest can show the visitor's country, region, city and network.
- Invalid header values do not replace the normal resolved address.
- Requests that still use `X-Forwarded-For` continue to work under the existing trusted-proxy rules.

This fixes the source address rather than hiding the proxy value in the digest. No city database, browser fingerprint or client data beyond the existing access-log fields is added.

---

## What it means

- The access log gets a more useful picture of where sign-ins come from.
- The daily digest's "Where" and "Network and browser" columns can distinguish real visitors instead of repeating the Fly/Amazon network.
- Sign-in throttling and connection-limit behavior continue to use HexDB's resolved client address.
- This is especially useful on hosted Fly lattices such as the public Playground.

Existing access-log entries retain the address HexDB recorded when they happened. The fix applies to new requests; it does not rewrite old entries or re-run geo-IP lookup for them.

---

## Rolled out

- 3.1.4 passed CI and was published as a GitHub release.
- It was rolled out to the HexDB Playground, Atmosfall and hxl-control.
- No upgrade step or data migration is needed.
