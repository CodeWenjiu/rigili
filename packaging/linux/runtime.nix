{ pkgs }:
let
  inherit (pkgs) lib;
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
in
{
  inherit appLibs vulkanDrivers;

  preFixup = ''
    wrapProgram $out/bin/rigili \
      --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath appLibs} \
      --prefix PATH : ${lib.makeBinPath [ pkgs.wl-clipboard pkgs.xdg-utils ]} \
      --run 'source ${vulkanDrivers}'
  '';

  meta = {
    description = "Native Bilibili desktop client for Linux";
    homepage = "https://github.com/CodeWenjiu/rigili";
    license = lib.licenses.gpl3Plus;
    mainProgram = "rigili";
    platforms = lib.platforms.linux;
  };
}
