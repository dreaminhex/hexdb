# What's New in HexDB 3.1.8

Source notes for a short HexDB Podcast episode.

## One small hardening fix

HexDB 3.1.8 changes one small allocation in partition layout handling.

When an administrator sets partition slices and hexes, HexDB already refuses inputs larger than the supported limits. The server now allocates the partition result with the fixed maximum size of 64 partitions instead of using the caller-provided input length as the allocation hint.

This does not change valid partition layouts, API responses or data placement. It makes malformed or unexpectedly large requests less able to influence memory allocation in that request path.

The change was found by CodeQL's uncontrolled-allocation-size review. The partition integration tests and Rust API checks cover the affected path.

## Upgrading

No data migration or configuration change is required. Upgrade normally from 3.1.7.
