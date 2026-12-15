{ lib, pkgs, ... }:
{
  # Configurations written before the rename keep working under the old name.
  imports = [ (lib.mkAliasOptionModule [ "programs" "sonora" ] [ "programs" "musicat" ]) ];

  options.programs.musicat = {
    enable = lib.mkEnableOption "Musicat, a desktop music player";

    package = lib.mkOption {
      type = lib.types.package;
    };

    settings = lib.mkOption {
      type = (pkgs.formats.json { }).type;
      default = { };
      example = {
        gapless = true;
        appearance = {
          theme = "dark";
          icons = "solar";
        };
      };
      description = ''
        Configuration written to {file}`$XDG_CONFIG_HOME/musicat-prototype/settings.json`.
        Same JSON keys as the app. Set keys are merged on switch and each launch;
        omitted keys, including resume and window bounds, are kept.
      '';
    };
  };
}
