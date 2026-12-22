# Security policy

## Reporting a vulnerability

Report vulnerabilities privately through **Security → Report a vulnerability** on the [FSX Core repository](https://github.com/fsx-framework/fsx-core/security). Do not open a public issue.

Include the version (`fsx-server version`), what an attacker can do, and the steps to reproduce it. Remove licenses, IP addresses, credentials and player data first.

## Supported versions

Security fixes go into the latest 1.x release.

## Trust model

| Boundary | Protection |
|---|---|
| Client → resource | The resource's own checks. The SDK takes the player from the runtime `source`, never from an argument. |
| Resource → `fsx_core` | The calling resource is identified by the runtime and limited to its approved grants. |
| `fsx_core` → core | Mutual TLS on a loopback address, one active adapter per world. |
| Core → database | Typed commands, checked arithmetic, receipt and audit in the same transaction. |
| Operator → world | File permissions, an exclusive world lock, audited commands. |

Grants limit mistakes between resources; they are not a sandbox. Every server resource runs in FXServer's trust domain, so install only code you trust.

## Hardening checklist

- Run the core under its own account. Keep `credentials/` and the data directory readable by that account only.
- Keep `adapter.cfg` outside your resources and out of version control.
- Leave `[adapter] listen` on loopback. The core refuses a public address.
- Approve only the grants and budgets a resource needs.
- Run `fsx-server check --config FILE --server-cfg server.cfg` and act on its advisories.
- Rotate credentials before they expire, and at once if a key may have leaked.
- Treat backups as personal data: encrypt and restrict them.
