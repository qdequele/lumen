-- Usage reports scoped to an account or a project read one group's rows over a
-- time window. With this index the window is part of the seek; the index on
-- `group_id` alone reads the group's whole history and filters it.
-- Additive: no row changes.
CREATE INDEX IF NOT EXISTS idx_usage_log_group_ts ON usage_log (group_id, ts);
