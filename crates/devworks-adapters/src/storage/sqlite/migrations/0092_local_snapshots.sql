CREATE TABLE local_snapshots (
    identity TEXT PRIMARY KEY NOT NULL
        CHECK(length(identity) = 64 AND identity NOT GLOB '*[^0-9a-f]*'),
    enabled INTEGER NOT NULL CHECK(enabled IN (0, 1)),
    state TEXT NOT NULL CHECK(state IN ('missing', 'invalid', 'ready')),
    pin_json TEXT NOT NULL CHECK(json_valid(pin_json)),
    capabilities_json TEXT NOT NULL CHECK(json_valid(capabilities_json))
) STRICT;
