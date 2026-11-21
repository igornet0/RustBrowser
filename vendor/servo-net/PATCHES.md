# Vendored `servo-net` patch

This directory is a copy of the published `servo-net` crate (version 0.5.0),
wired in through `[patch.crates-io]` in the workspace `Cargo.toml`.

## Why

hyper's HTTP/2 client defaults to a 16 KiB limit on the decoded response header
list (`DEFAULT_MAX_HEADER_LIST_SIZE`). Large sites exceed it: YouTube sends
roughly 20 KiB of headers (long `content-security-policy` and
`connection-allowlist-report-only` values), so h2 rejected the response with
`REQUEST_HEADER_FIELDS_TOO_LARGE`, the stream was reset, and the page failed to
load with `Could not load the requested page: client error (SendRequest)`.

## Change

Only one line differs from upstream, in `connector.rs`:

```rust
Client::builder(TokioExecutor {})
    .http1_title_case_headers(true)
    .http2_max_header_list_size(MAX_HEADER_LIST_SIZE) // 256 KiB, Chrome parity
    .build(InstrumentedConnector::from(connector))
```

## Updating

When Servo bumps `servo-net`, re-copy the new crate sources over this
directory and re-apply the `http2_max_header_list_size` call (and the
`MAX_HEADER_LIST_SIZE` constant). Then run `cargo update -p servo-net` if
Cargo does not pick the new version automatically.

Drop this patch entirely once upstream sets a browser-grade limit.
