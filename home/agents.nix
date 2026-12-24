{ lib, pkgs, ... }:
let
  header = ./agents/header.md;
  shareable = ./agents/AGENTS.md;
  answers = ./agents/answers.md;
  environment = "$HOME/.local/share/agents-private/ENVIRONMENT.md";
  work = "$HOME/.local/share/agents-private/AGENTS.md";
  antigravityRuleLimit = 24000;
  claudeTranscriptDays = 365;
  full = [
    header
    shareable
    answers
    environment
    work
  ];
  targets = {
    ".codex/AGENTS.md" = full;
    ".claude/CLAUDE.md" = full;
    ".config/opencode/AGENTS.md" = full;
    ".gemini/GEMINI.md" = [
      header
      shareable
    ];
    ".gemini/AGENTS.md" = [
      answers
      environment
      work
    ];
  };
in
{
  assertions = [
    {
      assertion =
        lib.stringLength (builtins.readFile header + builtins.readFile shareable) <= antigravityRuleLimit;
      message = "home/agents/header.md and home/agents/AGENTS.md together exceed Antigravity's ${toString antigravityRuleLimit}-byte rule file limit";
    }
  ];

  home.activation.agents = lib.hm.dag.entryAfter [ "writeBoundary" ] (
    lib.concatStrings (
      lib.mapAttrsToList (target: sources: ''
        run sh -c 'target="$1"; shift; mkdir -p "$(dirname "$target")" && cat "$@" > "$target.new" && chmod 444 "$target.new" && mv -f "$target.new" "$target"' _ "$HOME/${target}" ${
          lib.concatMapStringsSep " " (source: ''"${source}"'') sources
        }
      '') targets
    )
  );

  home.activation.claudeTranscriptRetention = lib.hm.dag.entryAfter [ "queueHooks" ] ''
    run sh -c '"$1" ".cleanupPeriodDays = $2" "$3" > "$3.new" && chmod --reference="$3" "$3.new" && mv -f "$3.new" "$3"' _ ${lib.getExe pkgs.jq} ${toString claudeTranscriptDays} "$HOME/.claude/settings.json"
  '';
}
