-- First-login tour completion state. A row means the user finished or skipped it;
-- Help's "Restart the tour" deletes the row.
CREATE TABLE user_tours (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    tour    TEXT NOT NULL,
    seen_at TEXT NOT NULL,
    PRIMARY KEY (user_id, tour)
);
