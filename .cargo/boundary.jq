# Reads `cargo metadata` and fails if mensor's crates and the harnesses reach each other,
# through any dependency, kind, target, rename or patch. A package's side is its folder, never
# its name: crates/ is mensor's and harnesses/ the harnesses', in the workspace or a git
# checkout. Both may reach a package in shared/, which may reach neither. A member in none of
# them fails, and so does any other path or git package both sides reach.
.workspace_root as $root
| (.packages | map({key: .id, value: .}) | from_entries) as $pkg
| (.resolve.nodes | map({key: .id, value: [.deps[].pkg]}) | from_entries) as $deps
| def folder($id):
    $pkg[$id] | if .source == null then .manifest_path | ltrimstr($root)
      else (.manifest_path | capture("/git/checkouts/[^/]+/[^/]+(?<p>/.*)") | .p) // "" end;
  def side($id):
    folder($id) | if startswith("/crates/") then "mensor" elif startswith("/harnesses/") then "harness" elif startswith("/shared/") then "shared" else null end;
  def local($id): $pkg[$id].source | . == null or startswith("git+");
  def reach($id):
    {seen: {}, todo: [$id]}
    | until(.todo == []; .todo[0] as $x | .todo |= .[1:]
        | if .seen[$x] then . else .seen[$x] = true | .todo += $deps[$x] end)
    | .seen | keys - [$id];
  [.workspace_members[] as $m | side($m) as $own | select($own) | reach($m)[] | {from: $m, to: ., own: $own}] as $edges
  | [.workspace_members[] | select(side(.) == null) | "\($pkg[.].name) is in none of crates/, harnesses/ and shared/"]
    + [$edges[] | side(.to) as $other | select($other and $other != .own and $other != "shared") | "\($pkg[.from].name) reaches \($pkg[.to].name)"]
    + [$edges | map(select(side(.to) == null and local(.to))) | group_by(.to)[]
        | select(map(.own) | unique | length > 1) | "both sides reach \($pkg[.[0].to].name)"]
| unique
| if . == [] then empty
  else "\(join("\n"))\nmensor's crates and the harnesses may not depend on each other\n" | halt_error(1) end
