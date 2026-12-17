-- Project groups (ADR 029): a group may carry the control-plane project it
-- belongs to. Set on a project group (a direct child of a top-level group
-- with an account_ref) and copied onto its pools. NULL = no project. Set at
-- creation, never changed.
ALTER TABLE budget_groups ADD COLUMN project_ref TEXT;
CREATE INDEX idx_budget_groups_project_ref ON budget_groups (project_ref);

-- Account virtual models move from one document per account to one per
-- (account, project); project_ref '' is the account-wide document (ADR 022).
-- SQLite cannot change a primary key in place, so the table is rebuilt.
CREATE TABLE account_virtual_models_v2 (
    account_ref TEXT NOT NULL,
    project_ref TEXT NOT NULL DEFAULT '',
    document    TEXT NOT NULL,
    hash        TEXT NOT NULL,
    generation  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    PRIMARY KEY (account_ref, project_ref)
);
INSERT INTO account_virtual_models_v2
    (account_ref, project_ref, document, hash, generation, updated_at)
SELECT account_ref, '', document, hash, generation, updated_at FROM account_virtual_models;
DROP TABLE account_virtual_models;
ALTER TABLE account_virtual_models_v2 RENAME TO account_virtual_models;
CREATE INDEX idx_account_virtual_models_generation
    ON account_virtual_models (generation);
