# Security Policy

## Supported Versions

Security fixes are applied to the latest `main` branch and the current minor release line.

| Version | Supported |
| --- | --- |
| `0.1.x` | Yes |

## Automated Security Checks

This repository runs automated security scanning via GitHub Actions:

- **RustSec (`cargo audit`):** Checks `Cargo.lock` against the RustSec Advisory Database on every push, pull request, and weekly schedule.
- **GitHub CodeQL:** Static security analysis for Rust uploaded to GitHub Code Scanning.
- **GitHub Dependency Review:** Blocks pull requests introducing high-severity dependency vulnerabilities.
- **Dependabot:** Automated weekly security and dependency updates for Cargo, Docker, and GitHub Actions.

## Reporting a Vulnerability

Please do **not** open a public GitHub issue for security vulnerabilities.

Instead, use GitHub's private **Security Advisories** feature (`Security` -> `Advisories` -> `Report a vulnerability`) on this repository. Include reproduction steps and affected endpoints or templates so we can verify and ship a patch quickly.
