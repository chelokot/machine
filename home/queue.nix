{
  config,
  lib,
  pkgs,
  ...
}:
let
  machine = "${config.home.homeDirectory}/.nix-profile/bin/machine";
  hook = matcher: command: {
    inherit matcher;
    hooks = [
      {
        type = "command";
        inherit command;
        timeout = 10;
      }
    ];
  };
  hooks = {
    SessionStart = [ (hook "" "${machine} brief") ];
    PreToolUse = [
      (hook "Bash" "${machine} guard --projects ${config.home.homeDirectory}/.local/share/agents-private/queue-projects")
      (hook "*" "${machine} handoff 350000")
    ];
    PostToolUse = [ (hook "*" "${machine} handoff 300000") ];
    UserPromptSubmit = [ (hook "" "cat ${config.home.homeDirectory}/.local/share/machine/home/agents/reminder.md") ];
  };
  merge = pkgs.writeText "merge-hooks.jq" ''
    reduce ($ours | to_entries[]) as $entry (.;
      .hooks[$entry.key] = ((.hooks[$entry.key] // [])
        | map(select(any(.hooks[].command; startswith($machine) or IN($entry.value[].hooks[].command)) | not))) + $entry.value)
  '';
in
{
  systemd.user.slices.queue = {
    Unit = {
      Description = "Commands started with machine run";
      X-SwitchMethod = "keep-old";
    };
    Slice.CPUWeight = 300;
  };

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
