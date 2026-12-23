# unmerge

Take a branch out of the integration branch, keeping the branch itself.

## Usage

```
git loom unmerge [<branch>] [-y]
```

### Arguments

| Argument | Description |
|----------|-------------|
| `<branch>` | A woven branch, by name or short ID. A picker opens if omitted. |

### Options

| Option | Description |
|--------|-------------|
| `-y`, `--yes` | Skip the confirmation before branches of yours move off a foreign branch. |

## What It Does

Removes the branch's commits from the integration branch. The branch keeps them, so [`merge`](merge.md) brings it back. To delete the branch and its commits instead, use [`drop`](drop.md).

- Branches sharing the same tip leave together, and the result names each one.
- A branch with another stacked on it is refused: unmerge the upper branch first.
- A [foreign branch](merge.md#foreign-branches) leaves with every merge of it, and loses its mark. Branches of yours stacked on it move onto the base, the ones stacked on them included, after a confirmation naming them. One with another foreign branch stacked on it is refused before anything moves: unmerge that one first. One merged at a tip it has since moved off is refused while nothing else holds that tip's commits: move it back there first.

## Examples

```bash
git loom unmerge feature-auth
# ✓ Unmerged `feature-auth` from integration branch
```

## Conflicts

If removing the commits conflicts, `unmerge` pauses: resolve and stage the files, then run [`loom continue`](continue.md), or [`loom abort`](abort.md) to return to before it. That includes a branch of yours whose commits need the foreign branch's to apply.
