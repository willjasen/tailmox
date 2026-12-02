# Python module layout branch

## Objective and initial state

Save the existing Python module relocation and related test edits on a separate `dev-` branch for later merge. The starting branch was `dev` at `a255fec`; `origin` points to the Tailmox GitHub repository. The worktree contained staged renames, unstaged deletions and test edits, and two untracked Python migration modules.

## Actions

- Created branch `dev-python-module-layout-20261201` from the current `dev` revision.
- Preserved the existing edits while reviewing references and test coverage.
- Run focused and complete local tests before committing.

## Verification and final state

Record test results, commit hash, and push status here before completion. No live Proxmox workflows are part of this task.

The full suite stopped at `tests/test-config-migration.sh`: running the moved monitor module resolves its stylesheet as `python/web/monitor-forms.css`, which does not exist. A reference scan also found remaining root-path assumptions in the launcher, service templates, and tests. The existing work is being saved as-is for follow-up; it is not ready to merge. No live Proxmox workflow was run.

The focused `bash tests/test-config-migration.sh` check reproduced the same missing stylesheet failure as the full suite. `git diff --cached --check` passed. The branch is intended for later review and merge; it was not deployed to a Proxmox host.
