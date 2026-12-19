# Releasing

1. Bump the version in `src-tauri/Cargo.toml` **and** `src-tauri/tauri.conf.json` (they must match), then refresh `Cargo.lock`:
   ```sh
   cd src-tauri && cargo check
   ```
2. Commit, push to `main`, wait for the **Tests** workflow to pass.
3. Tag and push:
   ```sh
   git tag v1.0.1 && git push origin v1.0.1
   ```
   The **Release** workflow checks that the tag equals `v<Cargo version>`, builds Apple silicon and Intel DMGs on GitHub's macOS runners, writes `SHA256SUMS.txt` and creates a **draft** release.
4. Review the draft, edit the notes, publish. The landing page (`site/`) reads the latest published release and fills in the download links.

## Signing

By default the app is signed ad hoc (`APPLE_SIGNING_IDENTITY=-`), so users must clear the Gatekeeper quarantine (documented in the README). To ship a notarized build, add these repository secrets and the workflow will use them automatically:

`APPLE_SIGNING_IDENTITY`, `APPLE_CERTIFICATE` (base64 `.p12`), `APPLE_CERTIFICATE_PASSWORD`, `APPLE_ID`, `APPLE_PASSWORD` (app-specific password), `APPLE_TEAM_ID`.

## GitHub Pages

In the repository settings, set **Pages → Source** to **GitHub Actions** once. The **Pages** workflow then deploys `site/` on every push that touches it.
