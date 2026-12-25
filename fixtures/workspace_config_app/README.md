# Pub workspace configuration fixture

Two output members plus the workspace root package share one label builder.
The root `build.yaml`/`build.alt.yaml` carry `global_options`; member
`build.alt.yaml` files exist to prove stock ignores them in workspace builds.
The watch group enables `track_source` so consumer labels include the
producer's Dart input and a handwritten `note.label.txt` source that shares
the generated suffix.
Run `WORKSPACE_CASE_GROUP=config,watch bash scripts/correctness_workspace.sh`.
