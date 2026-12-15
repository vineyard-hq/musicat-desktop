{ lib, pkgs, ... }:
{
  options.programs.musicat = {
    enable = lib.mkEnableOption "Musicat, a desktop music player";

    package = lib.mkOption {
      type = lib.types.package;
    };

    settings = lib.mkOption {
      type = (pkgs.formats.toml { }).type;
      default = { };
      example = {
        playback.gapless = true;
        appearance = {
          theme = "dark";
          icons = "solar";
        };
      };
      description = ''
        Configuration written to {file}`$XDG_CONFIG_HOME/musicat/settings.toml`.
        Same tables and keys as the app's file. Set keys are merged on switch and
        each launch, while omitted keys and the file's comments are kept. Keys spelt
        the way {file}`settings.json` spelt them are moved to their tables, with a
        warning. A {file}`settings.json` an older Musicat left is moved over by the
        app first, and the settings apply from the launch after that.
      '';
    };
  };
}
