# ADR 0075 — Limit inlining for compiled workers

- Status: Accepted
- Date: 2026-12-19
- Extends [ADR 0012](0012-machine-wide-cache.md)

## Decision

By default, pass `--extra-gen-snapshot-options=--inlining_depth_threshold=2`
to `dart compile exe` for newly compiled workers. Include the option in the
AOT cache key so old local and shared executables are revalidated under
the new policy. The kernel, manifest and explicit worker paths are unchanged.

The VM option is internal. If the CLI or VM rejects the option, discard
partial outputs and retry once with the SDK default. Other compiler errors
propagate normally. The cache key identifies the policy, including its
fallback for that SDK.

## Evidence

In a two-vCPU Linux rerun with a real application worker and two passes in
reverse order, compile time averaged 23.92 s at the SDK default, 21.46 s
at depth two and 18.79 s at depth one. Depth one increased the first edit
to 1.55–1.61 s, compared with 1.19–1.31 s at depth two. An earlier Linux
pair gave mixed compile results. These measurements cover a fresh executable
with a warm catalog and analyzer. They do not predict clean checkout time.

On macOS with Dart 3.14.3, the same comparison averaged 13.27 s at default
and 12.37 s at depth two. Both first edits averaged about 0.94 s. Verify
the output tree, cached parts, edit and reversal separately from timings.
