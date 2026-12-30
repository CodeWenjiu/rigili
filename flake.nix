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

          # Keep the package closure limited to what the native Vulkan + FFmpeg app loads.
          appLibs = with pkgs; [
            wayland
            wayland-protocols
            libxkbcommon
            libx11
            libxcb
            libxcb-util
            libxcb-wm
            libxcursor
            libxrandr
            libxi
            libxinerama
            libxext
            libxrender
            vulkan-headers
            vulkan-loader
            mesa
            libdrm
            fontconfig
            freetype
            harfbuzz
            ffmpeg-headless
            libva
            pipewire
            alsa-lib
          ];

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

          vulkanDrivers = pkgs.writeText "rigili-vulkan.sh" ''
            # Enumerating unrelated Mesa ICDs can map LLVM even on GPUs that never use it.
            rigili_vulkan_drivers() {
              local icds=/run/opengl-driver/share/vulkan/icd.d
              [[ -d $icds && -z ''${VK_ICD_FILENAMES:-} && -z ''${VK_DRIVER_FILES:-} && -z ''${VK_ADD_DRIVER_FILES:-} ]] || return 0
              local node driver file matches found drivers="" all=""
              for file in "$icds"/*.json; do
                [[ -f $file ]] && all=$all''${all:+:}$file
              done
              [[ -n $all ]] || return 0
              if [[ -z ''${VK_LOADER_DRIVERS_SELECT:-} && -z ''${VK_LOADER_DRIVERS_DISABLE:-} ]]; then
                for node in /sys/class/drm/renderD*/device/driver; do
                  driver=$(${pkgs.coreutils}/bin/readlink "$node") || { drivers=""; break; }
                  case ''${driver##*/} in
                    i915|xe) matches=( "$icds"/intel{,_hasvk}_icd*.json ) ;;
                    amdgpu) matches=( "$icds"/radeon_icd*.json "$icds"/amd_icd*.json ) ;;
                    nouveau) matches=( "$icds"/nouveau_icd*.json ) ;;
                    nvidia) matches=( "$icds"/nvidia_icd*.json ) ;;
                    *) drivers=""; break ;;
                  esac
                  found=""
                  for file in "''${matches[@]}"; do
                    [[ -f $file ]] || continue
                    found=1
                    [[ :$drivers: == *:"$file":* ]] || drivers=$drivers''${drivers:+:}$file
                  done
                  [[ -n $found ]] || { drivers=""; break; }
                done
              fi
              export VK_ICD_FILENAMES="''${drivers:-$all}"
            }
            rigili_vulkan_drivers
            unset -f rigili_vulkan_drivers
          '';

          desktopEntry = ./packaging/linux/rigili.desktop;
          desktopIcon = ./packaging/linux/icons/hicolor/scalable/apps/rigili.svg;
        in
        {
          inherit pkgs lib rustToolchain runtimeLibs appLibs buildTools profilingTools desktopEntry desktopIcon version vulkanDrivers;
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
                ./packaging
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

            preFixup = ''
              wrapProgram $out/bin/rigili \
                --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath ctx.appLibs} \
                --prefix PATH : ${lib.makeBinPath [ pkgs.wl-clipboard pkgs.xdg-utils ]} \
                --run 'source ${ctx.vulkanDrivers}'
            '';

            meta = {
              description = "Native Bilibili desktop client for Linux";
              homepage = "https://github.com/CodeWenjiu/rigili";
              license = lib.licenses.gpl3Plus;
              mainProgram = "rigili";
              platforms = lib.platforms.linux;
            };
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
