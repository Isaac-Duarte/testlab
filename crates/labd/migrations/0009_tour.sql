-- WP-16: the first-login tour is shown once per person. A row means they finished or
-- skipped it; Help's "Restart the tour" deletes the row. (0009: 0007 belongs to another
-- work package, 0008 is lifecycle.)
CREATE TABLE user_tours (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    tour    TEXT NOT NULL,
    seen_at TEXT NOT NULL,
    PRIMARY KEY (user_id, tour)
);
