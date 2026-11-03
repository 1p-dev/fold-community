# To do

## Security

What is left after the phase 0 fixes (only indexed files are served, links are never followed, stale rows are hidden and pruned, project roots are checked).

- Hard links that already existed when a file was indexed are still indexed and served under their own name; only a link made after indexing is caught, by the hash check.
- Some secret files are deliberately not caught by name: private keys with custom names outside dot folders (such as `keys/deploy_rsa`), and service-account keys not named `service-account…` or `service_account…`.
- MCP tool errors are sent as `is_error` instead of the protocol's `isError`, so some clients may not treat a refusal as an error.
- The search routes (MCP `memory_search`, REST search and `/context`) and the startup prune task have no end-to-end test, because they need Qdrant and an embedding provider.
- The root, symlink and case rules are untested on Windows and macOS; CI runs on Linux only.
- The race between the indexer's checks and its read is closed by reasoning (the open handle is checked against the path), not by a test.
- The prune deletes Qdrant vectors best-effort: if Qdrant is unreachable then, the vectors of pruned rows stay in Qdrant, unserved but stored.
- Admins can still root a project anywhere outside `/proc`, `/sys` and `/dev`, including another project's root or Fold's own data folder.
- The MCP access check is skipped when a tool's `project` argument is missing or not a string; the tool then fails to parse, so nothing leaks today, but the check should not depend on that.
- Projects are looked up by `id = ? OR slug = ?`, so a project whose slug equals another project's id is ambiguous; worth checking that access checks and reads always resolve the same project.
- The source download builds `Content-Disposition` from the file name without escaping it, so a quote in a name breaks the header.
- `FOLD_LOCAL_ROOTS` is documented in this repository but not yet in the wiki's configuration reference.
- Release notes still to write: no action for most installs; rotate keys if the install was shared with untrusted users, or if a project had a symlink to a secret file; set `FOLD_LOCAL_ROOTS` so non-admins can create local projects; on first start Fold prunes stored rows the new rules refuse, and projects rooted in `/proc`, `/sys` or `/dev` stop indexing.
