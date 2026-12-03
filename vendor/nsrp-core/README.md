# NSRP native file processing engine (vendored MIT source)

Upstream: https://github.com/UzuCore/NSRP, official main baseline
`6c63524f6028b5bdaa49fca981049712c7ecb733` (Stage 11000, release r72),
with selected native changes through development commit
`995c3ebd03129f3fe1f824ef72bce11d99cacbc3` (Stage 11018; upstream CI
47043922286 passed, not an official NSRP release).
Copyright (c) 2026 sinjunyoung; see [MIT](LICENSE.txt).

The native `formats`, `ops`, `crypto`, `keys`, `atomic_file`, `disk_space`,
`integrity`, `memory_budget`, and `process` source incorporates reviewed changes from those commits, including the
gamecard data presets. The selected changes include bounded native streaming,
cancellation and input identity checks, and verified direct NSP assembly.
NSL-specific compatibility adapters and XCI output callbacks are preserved. The NSL crate excludes
NSRP's UI, executable, application configuration and runtime asset extraction.
The workspace remains private to NSL. The historical `process` module is compiled only for tests. Production NSL calls the native-only metadata, selected merge, and keyed restore APIs without helper paths. No console helper executable is embedded.

NSL-specific adapters retain the selected merge callback (for the existing
format-preserving gamecard wrapper), expose the upstream NCZ preflight and
provide a read-only batched CNMT scan with cached keys. Existing NSL merge
journal, final verification and compressed-member reuse remain in the app.
The optional reference-tool comparisons in upstream ignored tests are not
production execution paths. Native 7z support uses sevenz-rust2 (Apache-2.0).
