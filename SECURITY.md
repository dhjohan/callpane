# Security Policy

## Supported Versions

CallPane is pre-1.0. Security fixes are applied only to the latest released
version. There are no long-term support branches. Upgrade to the newest release
to receive fixes.

| Version | Supported          |
| ------- | ------------------ |
| latest  | :white_check_mark: |
| older   | :x:                |

## Reporting a Vulnerability

**Do not report security vulnerabilities through public GitHub issues.**

Use [private vulnerability reporting](https://github.com/dhjohan/callpane/security/advisories/new)
(Repository **Security** tab -> **Report a vulnerability**). Reports are visible
only to the maintainers.

Include, where possible:

- Affected component and version/commit.
- Reproduction steps or a proof of concept.
- Impact assessment (what an attacker gains).
- Suggested remediation, if any.

## What to expect

- Acknowledgement within 5 business days.
- A severity assessment and remediation plan after triage.
- Coordinated disclosure: we ask for a 90-day window before public disclosure
  and will credit reporters in the advisory unless they prefer to stay anonymous.

Scope notes for later phases, so reporters know what is in and out of scope:

- In scope: the `callpane` CLI and desktop app behavior, including parsing of
  untrusted repository content, revision loading, and any bundled topic
  documented in AGENTS.md.
- Out of scope: vulnerabilities in third-party dependencies themselves (report
  upstream), and issues requiring an already-compromised machine.