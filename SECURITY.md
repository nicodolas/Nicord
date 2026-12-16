# Security Policy

## Supported Versions

| Version | Supported |
| --- | --- |
| `0.1.x` (`main`) | :white_check_mark: |

## Security Model Overview

- **Local-first**: Nicord has no backend server and never uploads tokens, webhook URLs, scenarios, or logs.
- **Secret storage (`src/secret_store.rs`, `src/crypto.rs`)**: Credentials are stored in the OS Keyring (Windows Credential Manager, macOS Keychain, Linux Secret Service) when available, with an AES-256-GCM encrypted fallback.
- **SSRF & Secret Scrubbing (`src/apidata.rs`, `src/webhook.rs`, `src/store.rs`)**: API fetch nodes validate HTTPS URLs, enforce host allowlists, and block private/loopback IPs; logs and error strings scrub secret tokens and webhook URLs.
- **Signed Releases (`src/updater.rs`, `.github/workflows/release.yml`)**: In-app updates verify an Ed25519 signature over `SHA256SUMS.txt` and the zip SHA-256 before staging.

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities (especially anything involving token leakage, SSRF bypass, or updater/signature bypass).

Instead, report privately via **GitHub Security Advisories** ("Report a vulnerability" in the repository's **Security** tab) with:
- A description of the issue and affected module/version.
- Steps or a minimal proof-of-concept to reproduce.

You can expect an initial acknowledgement within 72 hours and status updates until a fix is released.
