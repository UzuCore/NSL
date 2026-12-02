# NSRP native file processing engine (vendored MIT source)

Upstream: https://github.com/UzuCore/NSRP, official main commit
`6c63524f6028b5bdaa49fca981049712c7ecb733` (Stage 11000, release r72).
Copyright (c) 2026 sinjunyoung; see [MIT](LICENSE.txt).

The native `formats`, `ops`, `crypto`, `keys`, `atomic_file`, `disk_space`,
`integrity`, `memory_budget`, and `process` source is synchronized from that
commit, including the reviewed gamecard data presets. The NSL crate excludes
NSRP's UI, executable, application configuration and runtime asset extraction.
The workspace remains private to NSL. The historical `process` module is compiled only for tests. Production NSL calls the native-only metadata, selected merge, and keyed restore APIs without helper paths. No console helper executable is embedded.

NSL-specific adapters retain the selected merge callback (for the existing
format-preserving gamecard wrapper), expose the upstream NCZ preflight and
provide a read-only batched CNMT scan with cached keys. Existing NSL merge
journal, final verification and compressed-member reuse remain in the app.
The optional reference-tool comparisons in upstream ignored tests are not
production execution paths. Native 7z support uses sevenz-rust2 (Apache-2.0).
