ALTER TABLE owned_processes
  ADD COLUMN scope_verification_required INTEGER NOT NULL DEFAULT 0
  CHECK (scope_verification_required IN (0,1));
ALTER TABLE owned_processes ADD COLUMN scope_worktree_id TEXT;
CREATE INDEX process_scope_worktree ON owned_processes(scope_worktree_id, state, id)
  WHERE scope_worktree_id IS NOT NULL;
