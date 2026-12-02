# OpenCode v1 to v2 native migration fixture

Sanitized native output from official OpenCode 1.19.6 followed by OpenCode
2.4.3. The v1 database was seeded with valid OpenCode 1.19.6 message and part
payloads, then OpenCode 2.4.3 ran its own migrations. The checkpointed database
contains one session and three migrated messages in the legacy `message`/`part`
and current `session_v2`/`session_message` layouts.
It includes OpenCode's `kv` row `migration.v1-v2` with
`{"phase":"completed"}`, which is the authority marker used by the importer.

The assistant envelope is retained from the real migration and its content is
represented in the real `session_part` schema to exercise the split-part path.

Message text is authored test content. Identifiers and workspace paths were
consistently sanitized without changing schema, rowids, storage types, ordering,
timestamps, or overlap relationships. This fixture does not cover live
WAL/locking or the pre-split-v2 upgrade path.

The import test opens an ordinary SQLite reader on its disposable copy and holds
it to establish WAL/SHM coordination before ctx reads. The checkpointed fixture
retains WAL mode; it is not an absent-sidecar or offline-source test.

Database SHA-256:
`0a8588927a015318f0df600c76e0653b1583687a70b6343c56e12de606cc8482`.

The OpenCode schema is distributed under the adjacent upstream MIT license.
