{ lib, ... }:
let
  targets = [
    ".codex/AGENTS.md"
    ".claude/CLAUDE.md"
    ".config/opencode/AGENTS.md"
  ];
in
{
  home.activation.agents = lib.hm.dag.entryAfter [ "writeBoundary" ] (
    lib.concatMapStrings (target: ''
      run sh -c 'mkdir -p "$(dirname "$5")" && cat "$1" "$2" "$3" "$4" > "$5.new" && chmod 444 "$5.new" && mv -f "$5.new" "$5"' _ ${./agents/header.md} ${./agents/AGENTS.md} "$HOME/.local/share/agents-private/ENVIRONMENT.md" "$HOME/.local/share/agents-private/AGENTS.md" "$HOME/${target}"
    '') targets
  );
}
