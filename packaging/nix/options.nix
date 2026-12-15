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
        app first, and the settings apply from the launch after that. Musicat reads
        each merged file before it is written, and a merge it would refuse is skipped
        with a message. A `package` from before {file}`settings.toml` cannot take
        these settings and gets no merge. After rolling back to such a Musicat, check
        your opt-outs in the file it reads, {file}`settings.json`.
      '';
    };
  };
}
