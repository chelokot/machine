{
  config,
  lib,
  pkgs,
  ...
}:
{
  options.gpu.hip = lib.mkOption {
    type = lib.types.nullOr lib.types.package;
    default = null;
    description = "HIP runtime under every library name programs look for, on machines with an AMD GPU";
  };

  config.lib.gpu = {
    withHip =
      program:
      if config.gpu.hip == null then
        program
      else
        pkgs.writeShellScript (baseNameOf program) ''
          export LD_LIBRARY_PATH="${config.gpu.hip}/lib''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
          exec "${program}" "$@"
        '';
  };
}
