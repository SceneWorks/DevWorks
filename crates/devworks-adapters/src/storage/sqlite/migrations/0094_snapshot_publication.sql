ALTER TABLE local_snapshots ADD COLUMN publication INTEGER NOT NULL DEFAULT 0 CHECK (publication >= 0);
