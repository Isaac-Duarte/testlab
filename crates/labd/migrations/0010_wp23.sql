-- WP-23: whether the machine was running when a snapshot was taken through Testlab. Going
-- back to such a snapshot starts a stopped machine, so it needs the same RAM and quota
-- checks as Start. NULL: taken before this column existed (treated as "may start it").
ALTER TABLE snapshot_meta ADD COLUMN running INTEGER;
