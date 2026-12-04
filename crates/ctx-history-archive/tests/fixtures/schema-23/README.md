# Schema 23 archive restore fixture

The archive crate at `fd750829979a2d7aa4ae189d801cb4cc883a211d` produced this root.
The `archive()` test helper exported one synthetic record from
`record(&source(), "first session", 1, "firstarchivemarker")`. The `restore()` API
then imported that archive with the test helper's `options()`.

The fixture includes the owned snapshot and published lexical generation. The
test copies them to a private directory and seals the segment files before
opening the generation. Runtime locks and physical certification caches are
created on the test host.
