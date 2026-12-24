{
  config,
  lib,
  pkgs,
  ...
}:
let
  machine = "${config.home.homeDirectory}/.nix-profile/bin/machine";
  hooks = {
    SessionStart = {
      hooks = [
        {
          type = "command";
          command = "${machine} brief";
          timeout = 10;
        }
      ];
    };
    PreToolUse = {
      matcher = "Bash";
      hooks = [
        {
          type = "command";
          command = "${machine} guard --projects ${config.home.homeDirectory}/.local/share/agents-private/queue-projects";
          timeout = 10;
        }
      ];
    };
  };
  merge = pkgs.writeText "merge-hooks.jq" ''
    reduce ($ours | to_entries[]) as $entry (.;
      .hooks[$entry.key] = ((.hooks[$entry.key] // []) | map(select(any(.hooks[].command; startswith($machine)) | not))) + [$entry.value])
  '';
in
{
  home.activation.queueHooks = lib.hm.dag.entryAfter [ "writeBoundary" ] ''
    run ${pkgs.writeShellScript "queue-hooks" ''
      set -eu
      settings="$HOME/.claude/settings.json"
      mkdir -p "$HOME/.claude"
      [ -s "$settings" ] || echo '{}' > "$settings"
      merged="$(${lib.getExe pkgs.jq} --arg machine ${machine} --argjson ours ${lib.escapeShellArg (builtins.toJSON hooks)} --from-file ${merge} "$settings")"
      printf '%s\n' "$merged" > "$settings.new"
      chmod --reference="$settings" "$settings.new"
      mv -f "$settings.new" "$settings"
    ''}
  '';
}
