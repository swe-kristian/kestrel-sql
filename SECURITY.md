# Security policy

## Supported versions

| Version | Supported |
| --- | --- |
| 1.0.x | yes |
| older | no |

## Threat model

kestrel-sql is an embedded library and a local shell. It has no network
listener and no authentication. The trust boundary is the process: any code
that can call the library can read and write the database.

Security boundaries:

- Database file: plaintext. Protect it with filesystem permissions and disk
  encryption.
- WAL and checkpoint: plaintext. A copy of the WAL can reveal recent writes.
- Shell: a development tool. It executes SQL from the user and from standard
  input. Do not expose it to untrusted input.
- SQL: the parser has no `LOAD_FILE`, `COPY TO`, or extension mechanism, so a
  query cannot read arbitrary files through SQL.

Out of scope for 1.0.0:

- Encryption at rest.
- Row-level or column-level access control.
- Audit logging.
- Protection from a malicious process with filesystem access.
- A network server with authentication.

## Reporting a vulnerability

Email security@kristian-espedido.github.io with a description, the affected
version, the reproduction steps, and the impact. Do not open a public issue.

You will receive an acknowledgement within three business days. If a fix is
warranted, a patch release will be issued and the reporter will be credited in
the changelog unless they prefer otherwise.

## Safe deployment checklist

- Put the database, WAL, and checkpoint on encrypted storage with restricted
  permissions.
- Run the process as an unprivileged user.
- Do not expose the shell to untrusted standard input in a multi-user system.
- Back up the database and its WAL together.
- Validate SQL from untrusted sources before passing it to the library.
