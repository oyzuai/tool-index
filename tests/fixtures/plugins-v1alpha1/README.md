# Vendored plugins-v1alpha1 contract files

Copied unchanged from `oyzuai/oyzu` at commit
`2434306bfc6e06cd9c2452b1c3e4213676d8f2e2`
(`docs/contracts/plugins-v1alpha1/`). The canonical contract lives there; these
copies let the release tool's tests run without access to private oyzu. To
refresh, copy the same files from a newer oyzu commit and update this SHA; the
tests then show whether the port in `src/plugins.rs` still agrees.

One rule is deliberately stricter here: a company catalog may route an official
package through its own mirror, but this official catalog never does, so the
tests expect that one valid case to be refused.
