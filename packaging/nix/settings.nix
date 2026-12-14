{
  lib,
  pkgs,
  package,
  settings,
}:
let
  json = pkgs.formats.json { };
  generated = json.generate "musicat-settings.json" ({ version = 1; } // settings);
  apply = pkgs.writeShellApplication {
    name = "musicat-apply-settings";
    runtimeInputs = [
      pkgs.coreutils
      pkgs.jq
    ];
    text = ''
      generated=$1
      dest="''${XDG_CONFIG_HOME:-$HOME/.config}/musicat-prototype/settings.json"
      # A settings file linked from elsewhere is merged where it points, so the link survives.
      if [[ -L "$dest" ]]; then
        dest=$(readlink -m "$dest")
      fi
      mkdir -p "$(dirname "$dest")"
      if [[ -f "$dest" ]]; then
        tmp=$(mktemp "$dest.XXXXXX")
        trap 'rm -f "$tmp"' EXIT
        # Musicat starts on its defaults from a malformed file, so a failed merge never stops it.
        if jq --indent 2 -s '.[0] * .[1]' "$dest" "$generated" > "$tmp"; then
          mv "$tmp" "$dest"
        else
          echo "musicat: kept $dest as it is, since it could not be merged" >&2
        fi
      else
        install -m600 "$generated" "$dest"
      fi
    '';
  };
  merge = "${lib.getExe apply} ${generated}";
  alsaPluginDir = pkgs.symlinkJoin {
    name = "musicat-alsa-plugins";
    paths = [
      "${pkgs.pipewire}/lib/alsa-lib"
      "${pkgs.alsa-plugins}/lib/alsa-lib"
    ];
  };
  wrapped = pkgs.symlinkJoin {
    name = "musicat";
    paths = [ package ];
    nativeBuildInputs = [ pkgs.makeWrapper ];
    postBuild = ''
      rm -f $out/bin/musicat $out/bin/sonora
      ln -s musicat $out/bin/sonora
      makeWrapper ${lib.getExe package} $out/bin/musicat \
        ${lib.optionalString pkgs.stdenv.hostPlatform.isLinux "--set ALSA_PLUGIN_DIR ${alsaPluginDir}"} \
        ${lib.optionalString (settings != { }) "--run ${lib.escapeShellArg merge}"}
    '';
  };
in
{
  package = wrapped;
  inherit merge;
}
