{
  description = "Rigili - a native Bilibili desktop client for Linux, built with Rust and CPUI";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = nixpkgs.lib.genAttrs systems;

      perSystem = system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ (import rust-overlay) ];
          };
          lib = pkgs.lib;

          version = (fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;

          rustToolchain = pkgs.rust-bin.stable.latest.default.override {
            extensions = [ "rust-src" "llvm-tools" ];
          };

          runtimeLibs = appLibs ++ (with pkgs; [
            vulkan-validation-layers
            openssl
            zstd
          ]);

          runtime = import ./packaging/linux/runtime.nix { inherit pkgs; };
          inherit (runtime) appLibs vulkanDrivers;

          buildTools = with pkgs; [
            just
            pkg-config
            cmake
            clang
            mold
            rustToolchain
            sccache

            # Comment pictures copy through the Wayland clipboard
            wl-clipboard

            # Desktop entry and icon installation
            librsvg
            desktop-file-utils
          ];

          profilingTools = with pkgs; [
            perf
            flamegraph
            heaptrack
            hyperfine
          ];

          desktopEntry = ./packaging/linux/rigili.desktop;
          desktopIcon = ./packaging/linux/icons/hicolor/scalable/apps/rigili.svg;
        in
        {
          inherit pkgs lib runtime rustToolchain runtimeLibs appLibs buildTools profilingTools desktopEntry desktopIcon version vulkanDrivers;
        };
    in
    {
      devShells = forAllSystems (system:
        let
          ctx = perSystem system;
          inherit (ctx) pkgs;
          shell = pkgs.mkShell {
            nativeBuildInputs = ctx.buildTools ++ ctx.profilingTools;
            buildInputs = ctx.runtimeLibs;

            RUST_BACKTRACE = "1";
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath ctx.runtimeLibs;

            shellHook = ''
              # 显式覆盖父进程（例如在别的项目 direnv 会话里启动的编辑器）
              # 可能继承到指向其他项目的 RUSTC_WRAPPER / SCCACHE_DIR。
              export RUSTC_WRAPPER=sccache
              export SCCACHE_DIR="$PWD/.sccache"

              # llvm-profdata/llvm-cov ship inside the rustc sysroot, not the
              # toolchain bin directory.
              export PATH="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin:$PATH"

              source ${ctx.vulkanDrivers}

              echo "Rigili dev shell - $(rustc --version)"
            '';
          };
        in
        {
          default = shell;
          ci = shell.overrideAttrs (_: {
            FONTCONFIG_FILE = pkgs.makeFontsConf {
              fontDirectories = [ pkgs.noto-fonts-cjk-sans ];
              impureFontDirectories = [ ];
              includes = [ ];
            };
          });
        });

      packages = forAllSystems (system:
        let
          ctx = perSystem system;
          inherit (ctx) pkgs lib;
        in
        {
          default = pkgs.rustPlatform.buildRustPackage {
            pname = "rigili";
            version = ctx.version;

            src = lib.fileset.toSource {
              root = ./.;
              fileset = lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./README.md
                ./LICENSE
                ./crates
                ./.cargo
              ];
            };

            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [ "-p" "rigili_cpui" ];
            doCheck = false;

            nativeBuildInputs = with pkgs; [
              pkg-config
              cmake
              clang
              mold
              librsvg
              makeWrapper
              wayland-protocols
            ];

            buildInputs = ctx.appLibs;

            postInstall = ''
              install -Dm644 ${ctx.desktopEntry} $out/share/applications/rigili.desktop
              install -Dm644 ${ctx.desktopIcon} $out/share/icons/hicolor/scalable/apps/rigili.svg
              install -Dm644 ${./LICENSE} $out/share/licenses/rigili/LICENSE
              for size in 16 24 32 48 64 128 256 512; do
                install -d $out/share/icons/hicolor/''${size}x''${size}/apps
                rsvg-convert -w $size -h $size ${ctx.desktopIcon} \
                  -o $out/share/icons/hicolor/''${size}x''${size}/apps/rigili.png
              done
            '';

            inherit (ctx.runtime) preFixup meta;
          };

          release = import ./packaging/linux/archive.nix {
            inherit pkgs system;
            package = self.packages.${system}.default;
            lock = builtins.fromJSON (builtins.readFile ./flake.lock);
          };
        });

      apps = forAllSystems (system: {
        default = {
          type = "app";
          program = "${self.packages.${system}.default}/bin/rigili";
        };
      });

      overlays.default = final: prev: {
        rigili = self.packages.${prev.stdenv.hostPlatform.system}.default;
      };
    };
}
