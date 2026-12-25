{
  imports = [
    ../home/aws-sso.nix
    ../home/hyprland.nix
  ];
  systemd.user.sessionVariables.GSK_RENDERER = "gl";
}
