{ config, pkgs, ... }:
{
  gpu.hip = pkgs.runCommand "hip" { } ''
    mkdir -p "$out/lib"
    ln -s ${pkgs.rocmPackages.clr}/lib/*.so* "$out/lib/"
    ln -s libamdhip64.so.7 "$out/lib/libamdhip64.so.6"
  '';
  xdg.configFile."systemd/user/uresourced.service".source = config.lib.file.mkOutOfStoreSymlink "/dev/null";
}
