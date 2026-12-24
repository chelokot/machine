{
  config,
  lib,
  pkgs,
  ...
}:
let
  machine = "${config.home.homeDirectory}/.nix-profile/bin/machine";
in
{
  home.activation.kubeCredentials = lib.hm.dag.entryAfter [ "writeBoundary" ] ''
    kubeconfig="${config.home.homeDirectory}/.kube/config"
    if [ -e "$kubeconfig" ]; then
      run ${lib.getExe pkgs.yq-go} -i '(.users[].user.exec | select(.command == "aws")) |= (.args = ["kube-credential", "--", "aws"] + .args | .command = "${machine}")' "$kubeconfig"
    fi
  '';
}
