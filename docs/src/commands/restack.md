# restack

Move a woven branch, with the branches stacked on it, onto another woven branch, or back onto the base.

## Usage

```
git loom restack <branch> [--on <branch>]
```

### Arguments

| Argument | Description |
|----------|-------------|
| `<branch>` | A woven branch, by name or short ID. |

### Options

| Option | Description |
|--------|-------------|
| `--on <branch>` | The woven branch to stack it on, by name or short ID. Default: the upstream base. |

## What It Does

The branch's commits, every branch at its tip and every branch stacked above it move together in one rebase. The branches below it stay where they are and keep their own merge.

- Each branch keeps its name, its tracking config and its commits' short IDs, so `push` still finds its PR.
- A target with branches stacked on it keeps them on top: the moved branches go in between.
- The target may be a colleague's [foreign](merge.md#foreign-branches) branch: the moved branches stack on its tip, which is never rewritten. Without `--on`, they move off it and it stays merged.
- Refused before anything changes: a foreign branch itself, a target that moves with the branch, a branch already on that target or already on the base, and a branch or target that isn't woven.

## Examples

```bash
git loom restack feature-b --on feature-a
# ✓ Moved `feature-b`, `feature-c` onto `feature-a`

git loom restack feature-b
# ✓ Moved `feature-b`, `feature-c` onto the base
```

## Conflicts

If the move conflicts, `restack` pauses. Resolve and stage the files, then run [`loom continue`](continue.md), which pauses again on a later conflict, or [`loom abort`](abort.md) to return to before the move.
