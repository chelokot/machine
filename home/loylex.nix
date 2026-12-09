{ machine, ... }:
let
  port = 7477;
  gatewayKey = "BFRu1DbAh0Qii_s9mROxyw2VDBPPAoW-FSFi96lqkdbj8nvc4kwWrjOYSRpDrA29i_XdsqUuTIqamtBRV7TTb6g";
in
{
  systemd.user.services.loylex = {
    Unit.Description = "Status and approved Loylex commands for this machine, on its tailnet address only";
    Service = {
      Environment = "PATH=/usr/local/bin:/usr/bin";
      ExecStart = "${machine}/bin/machine serve --key ${gatewayKey} --port ${toString port} --container dev";
      Restart = "always";
      RestartSec = "10s";
    };
    Install.WantedBy = [ "default.target" ];
  };
}
