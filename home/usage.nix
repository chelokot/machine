{ lib, machine, ... }:
let
  port = 7478;
  observed = [
    "fedora-laptop-brasov"
    "fedora-pc-odesa"
  ];
in
{
  systemd.user.services.machine-usage = {
    Unit.Description = "Record what memory, CPU and GPU are spent on and show it on this machine's tailnet address";
    Service = {
      Environment = "PATH=/usr/local/bin:/usr/bin";
      ExecStart = "${machine}/bin/machine observe --port ${toString port} ${
        lib.concatMapStringsSep " " (name: "--peer ${name}") observed
      }";
      Restart = "always";
      RestartSec = "10s";
    };
    Install.WantedBy = [ "default.target" ];
  };
}
