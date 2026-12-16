# HexDB 3.2.3 | Draft — release blocked

The tagged build failed its CI gate and was not released. Durable integration
delivery is still in development: the prototype is not connected to a
production dispatcher. Earlier builds exposed unsealed document snapshots;
existing on-disk records are not automatically rewritten. Do not present
delivery, recovery or permission guarantees as complete.

Fly customer-to-lattice WireGuard connectivity has not been tested with real
peers, and the Stripe catalog entry has not been verified live. Prepare final
podcast notes only after these checks and the release gate pass.
