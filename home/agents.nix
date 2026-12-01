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
      run sh -c 'mkdir -p "$(dirname "$4")" && cat "$1" "$2" "$3" > "$4.new" && chmod 444 "$4.new" && mv -f "$4.new" "$4"' _ ${./agents/AGENTS.md} "$HOME/.local/share/agents-private/ENVIRONMENT.md" "$HOME/.local/share/agents-private/AGENTS.md" "$HOME/${target}"
    '') targets
  );
}
