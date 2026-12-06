-- Existing flat cards remain non-dispatching members.
ALTER TABLE team_card ADD COLUMN kind TEXT NOT NULL DEFAULT 'one_shot'
    CHECK (kind IN ('lead','one_shot','resident','review'));
