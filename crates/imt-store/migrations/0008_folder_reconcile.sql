-- Last successful recent UID probe and the remaining historical scan.
-- Bounds are inclusive. NULL means there is no batch left to run.
CREATE TABLE folder_reconcile (
    folder_id BLOB PRIMARY KEY REFERENCES folders(id) ON DELETE CASCADE,
    uid_validity INTEGER NOT NULL,
    uid_next INTEGER NOT NULL,
    server_count INTEGER NOT NULL,
    history_upper INTEGER,
    repeat_upper INTEGER,
    last_attempt INTEGER NOT NULL DEFAULT 0
);
