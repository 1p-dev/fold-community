# Security policy

## Reporting a vulnerability

Report privately, either through GitHub's private vulnerability reporting on the repository (Security > Report a vulnerability) or by email to hello@1p.dev with "Security" in the subject. Do not open a public issue, pull request or discussion for anything you believe is a vulnerability.

Fold Community has no bug bounty programme and offers no guaranteed response time. Reports are read and answered in good faith as capacity allows.

A useful report includes:

- A short description and your own severity estimate.
- The affected component, as a file path and line range.
- The commit or release, the deployment shape (for example Docker Compose, Kubernetes or bare metal) and the operating system. For a released version, include evidence from the release tag or published image, not only `main`.
- A reproduction against `main` or the latest release.
- For an exposed secret, what shows that the credential belongs to this project or grants access to infrastructure it operates, rather than being a third-party or user-controlled secret.
