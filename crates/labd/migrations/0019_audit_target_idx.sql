-- Speed up per-target (e.g. per-machine) audit log pagination and total counts.
CREATE INDEX audit_target_id ON audit_log (target_id, id DESC);
