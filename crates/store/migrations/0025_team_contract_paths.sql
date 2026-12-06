-- Normalized journal key -> workspace-relative display path, frozen at admission.
ALTER TABLE team_card ADD COLUMN needs_paths TEXT;
CREATE INDEX team_contract_producer ON team_card(needs_producer) WHERE needs_paths IS NOT NULL;
