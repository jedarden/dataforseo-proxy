# Constraints

- **Public repository.** Code, commits, documents and beads are all public. Never name keywords, domains, budgets per real project, or other repositories that use the proxy. Use `example-project` and sandbox data.
- **Fixtures come from the sandbox.** Real responses are paid data about private research. `scripts/check-public.sh` rejects fixtures that are not marked as sandbox.
- **Credentials.** Referenced by path or file name, never by value, in every file, log, commit and bead.
- **Deployment is GitOps.** Manifests are changed in the private GitOps repository and synced by ArgoCD. Nobody edits the cluster directly.
- **No shell in production.** There is no write or exec access to the cluster from development machines, so anything an operator needs must be a route, a configuration value, or automatic.
- **CI is Argo Workflows.** No GitHub Actions. The GitHub repository is a read-only mirror.
