{ pkgs, exposedcat-dotfiles, ... }:
let
  source = "${exposedcat-dotfiles}/hyprland";
  helper = pkgs.rustPlatform.buildRustPackage {
    pname = "dotfiles-desktop";
    version = exposedcat-dotfiles.shortRev;
    src = "${source}/native";
    cargoLock.lockFile = "${source}/native/Cargo.lock";
    nativeBuildInputs = [ pkgs.pkg-config ];
    buildInputs = [
      pkgs.glib
      pkgs.sqlite
    ];
    postPatch = ''
      substituteInPlace src/desktop.rs src/portals.rs src/shell.rs \
        --replace-quiet /usr/bin/quickshell ${pkgs.quickshell}/bin/quickshell \
        --replace-quiet /usr/bin/hyprlock ${pkgs.hyprlock}/bin/hyprlock
    '';
  };
in
{
  home.packages = with pkgs; [
    hyprland
    quickshell
    grim
    hyprlock
    uwsm
    helper
  ];
  xdg.configFile = {
    "hypr".source = pkgs.runCommand "hypr-config" { } ''
      mkdir -p "$out/bin"
      cp -r ${source}/config/. "$out/"
      ln -s ${helper}/bin/dotfiles-desktop "$out/bin/dotfiles-desktop"
    '';
  };
}
