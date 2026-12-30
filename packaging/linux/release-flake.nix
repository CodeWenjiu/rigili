{
  description = "Rigili prebuilt Linux client";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      inherit (builtins.fromJSON (builtins.readFile ./release.json)) system version;
      pkgs = nixpkgs.legacyPackages.${system};
      runtime = import ./runtime.nix { inherit pkgs; };
      loader = pkgs.stdenv.cc.bintools.dynamicLinker;
      libraries = pkgs.lib.makeLibraryPath (runtime.appLibs ++ [ pkgs.stdenv.cc.cc.lib pkgs.glibc ]);
    in
    {
      packages.${system}.default = pkgs.stdenvNoCC.mkDerivation {
        pname = "rigili-bin";
        inherit version;
        inherit (runtime) preFixup meta;
        dontUnpack = true;
        dontBuild = true;
        nativeBuildInputs = [ pkgs.makeWrapper pkgs.patchelf ];

        installPhase = ''
          runHook preInstall
          install -Dm755 ${./rigili} "$out/bin/rigili"
          cp -r ${./share} "$out/share"
          patchelf --set-interpreter ${loader} --set-rpath '${libraries}' "$out/bin/rigili"
          runHook postInstall
        '';

        doInstallCheck = true;
        installCheckPhase = ''
          ${loader} --list "$out/bin/.rigili-wrapped" >/dev/null
        '';
      };

      overlays.default = final: prev: {
        rigili = self.packages.${prev.stdenv.hostPlatform.system}.default;
      };
    };
}
