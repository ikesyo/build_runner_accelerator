# Pub workspace configuration fixture

Two output members plus the workspace root package share one label builder.
The root `build.yaml`/`build.alt.yaml` carry `global_options`; member
`build.alt.yaml` files exist to prove stock ignores them in workspace builds.
Run `WORKSPACE_CASE_GROUP=config bash scripts/correctness_workspace.sh`.
