{ pkgs, system, package, lock }:
let
  inherit (package) version;
  releaseInfo = builtins.toFile "release.json" (builtins.toJSON { inherit system version; });
  releaseLock = builtins.toFile "flake.lock" (builtins.toJSON {
    inherit (lock) root version;
    nodes = {
      inherit (lock.nodes) nixpkgs;
      root.inputs.nixpkgs = "nixpkgs";
    };
  });
in
pkgs.runCommand "rigili-${system}.tar.gz" { } ''
  mkdir rigili
  install -m755 ${package}/bin/.rigili-wrapped rigili/rigili
  cp -r ${package}/share rigili/
  cp ${./release-flake.nix} rigili/flake.nix
  cp ${./runtime.nix} rigili/runtime.nix
  cp ${releaseInfo} rigili/release.json
  cp ${releaseLock} rigili/flake.lock
  chmod -R u+w rigili
  tar --sort=name --mtime=@1 --owner=0 --group=0 --numeric-owner -czf "$out" rigili
''
