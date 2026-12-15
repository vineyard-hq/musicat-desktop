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
      # Musicat starts on its defaults whatever the file holds, so a merge that cannot run, on a
      # malformed file or one linked into a read-only folder such as the Nix store, never stops it.
      merge() {
        mkdir -p "$(dirname "$dest")" || return 1
        if [[ ! -f "$dest" ]]; then
          install -m600 "$generated" "$dest"
          return
        fi
        tmp=$(mktemp "$dest.XXXXXX") || return 1
        jq --indent 2 -s '.[0] * .[1]' "$dest" "$generated" > "$tmp" && mv "$tmp" "$dest"
      }
      tmp=
      trap 'rm -f "$tmp"' EXIT
      merge || echo "musicat: kept $dest as it is, since it could not be merged" >&2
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
