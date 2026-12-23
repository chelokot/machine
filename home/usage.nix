{
  config,
  lib,
  machine,
  ...
}:
let
  port = 7478;
  observed = [
    "fedora-laptop-brasov"
    "fedora-pc-odesa"
  ];
in
{
  systemd.user.services.machine-usage = {
    Unit.Description = "Record what memory, CPU and GPU are spent on, queue heavy commands and watch the machine's health";
    Service = {
      Environment = "PATH=/usr/local/bin:/usr/bin";
      ExecStart = "${machine}/bin/machine observe --port ${toString port} ${
        lib.concatMapStringsSep " " (name: "--peer ${name}") observed
      }${lib.optionalString (config.gpu.hip != null) " --hip ${config.gpu.hip}/lib/libamdhip64.so"}";
      Restart = "always";
      RestartSec = "10s";
    };
    Install.WantedBy = [ "default.target" ];
  };
}
