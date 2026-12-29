# Bugs

1. An entry is removed entirely when completely resolved. No historical record
   stays here.
2. Stable IDs never change and are never reused; removal leaves a gap.
3. An entry adjudicated against, verified incorrect, or whose outcome is that no
   action is taken owes comments at the code sites it names - and, where the
   claim touches a documented contract, the relevant `reference/` or `docs/`
   page - before the entry is removed, so the finding is not hunted again.
4. Once all findings are resolved, the file gets deleted.
5. Finding IDs are never written into the code or other documents. They are
   stable only until this document is drained; the next hunt writes new ones,
   and they are never deduplicated through git history. Carry the context
   inline instead.

Defects the design hunt turned up. The hunters read code and ran no builds or
tests. **[external]** marks a claim that rests on how an outside tool or registry
behaves and that the hunter did not confirm. "Reported by" names the scopes a
finding arrived from.

# Finding projects and declarations

## BUG-175 - ncu still misses some Yarn Berry and pnpm workspace boundaries

Berry uses the nearest yarn.lock and discovers workspaces recursively. A member's
own workspaces can add children outside the root's patterns. The one-level
membership test in ncu can treat a grandchild as standalone or let an outer
claim cross a nearer lock. A target reached only through an alias the root
globbed can also be rejected by Berry as outside the project.

pnpm starts from the real working directory. ncu stops at the nearest
pnpm-workspace.yaml on the lexical path. A symlinked project can therefore
get another workspace's lock and registry selectors. Exercise both a run from
the root and one from the linked member before changing the lookup.

See [Berry project discovery](https://github.com/yarnpkg/berry/blob/master/packages/yarnpkg-core/sources/Project.ts)
and [pnpm workspace discovery](https://github.com/pnpm/pnpm/blob/v10.34.0/workspace/find-workspace-dir/src/index.ts).

Reported by: manifests (detector manager-rules review).

## BUG-178 - ncu cannot resolve pnpm importers outside the lock directory

A pnpm workspace can name a sibling such as `../shared`. Membership rejects
parent components, discovery walks descendants, the owner search walks
ancestors and `importer_key` rejects `..`. Supporting this layout needs a
shared decision about workspace boundaries for discovery, lock lookup and
writes. Simply accepting parent components would also admit paths such as
`symlink/../core` that cannot be normalized lexically.

Reported by: manifests (detector manager-rules review).

# Establishing installed versions

## BUG-042 - Some Python locks still lack proof of declaration coverage

- With a single discovered requirements root, pcu follows the convention that
  `requirements.lock` belongs to it. The lock may instead have been compiled
  from a separate `requirements.in` or another input outside discovery. A
  generated header can supply contrary evidence, but it is optional and
  customizable, paths have no recorded working directory, and constraint
  inputs differ from positional ones. Multiple independent roots already
  give an unknown baseline.
- Legacy Poetry and PDM locks can omit group metadata. A matching transitive
  pin can still be taken as evidence for a default-group declaration. PDM
  metadata listing several groups also cannot by itself place a package in
  one of them. Decide what evidence suffices when the package has no group
  list. Explicit exclusions and conditional pins already block updates.

Reported by: installed, version-model, manifests, orchestration.
