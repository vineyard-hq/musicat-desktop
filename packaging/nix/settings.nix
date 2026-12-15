{
  lib,
  pkgs,
  package,
  settings,
}:
let
  toml = pkgs.formats.toml { };

  # The map from each key of the settings.json an older Musicat kept to its place in
  # settings.toml, as `PLACES` in crates/state/src/settings/file.rs lays them out.
  moved = lib.importJSON ./legacy-keys.json;
  split = lib.splitString ".";

  # A key counts as spelt the old way when it moved and is set, unless its new place is inside
  # a table of the old name and the value is that table, as with `equalizer`.
  isOld =
    from:
    let
      path = split from;
    in
    moved.${from} != from
    && lib.hasAttrByPath path settings
    && !(lib.hasPrefix "${from}." moved.${from} && lib.isAttrs (lib.getAttrFromPath path settings));
  renamed = lib.filter isOld (lib.attrNames moved);
  dropped = lib.filter (key: !lib.isAttrs settings.${key} && !(moved ? ${key})) (
    lib.attrNames settings
  );
  warnings =
    lib.optional (renamed != [ ]) ''
      programs.musicat.settings uses the key names of the settings.json an older Musicat kept.
      They are applied under their new names for now, but rename them in your configuration:
      ${lib.concatMapStringsSep "\n" (from: "  ${from} -> ${moved.${from}}") renamed}''
    ++ lib.optional (dropped != [ ]) ''
      programs.musicat.settings holds keys settings.toml no longer has, so they are left out:
      ${lib.concatStringsSep ", " dropped}'';

  without =
    path: attrs:
    if lib.length path == 1 then
      removeAttrs attrs path
    else
      attrs // { ${lib.head path} = without (lib.tail path) attrs.${lib.head path}; };
  # The values set under old key names, at their new places.
  fromOld = lib.foldl' (
    acc: from:
    lib.recursiveUpdate acc (
      lib.setAttrByPath (split moved.${from}) (lib.getAttrFromPath (split from) settings)
    )
  ) { } renamed;
  # The rest of the settings, without the old keys and without top-level keys that are not a
  # table, since settings.toml has nothing else at its top. A table only the move emptied goes,
  # while one set empty on purpose stays, since an empty `panels` means empty slots.
  rest = lib.filterAttrs (key: value: lib.isAttrs value && (value != { } || settings.${key} == { })) (
    lib.foldl' (acc: from: without (split from) acc) settings renamed
  );
  # A key already spelt the new way wins over its old spelling.
  generated = toml.generate "musicat-settings.toml" (lib.recursiveUpdate fromOld rest);

  # Edits settings.toml in place, so comments and the preferences the configuration leaves out
  # stay. The packaged Musicat reads every file before it is written, and a package that cannot,
  # such as one that still keeps settings.json, is never run and gets no merge. It reports what
  # it could not do and never fails.
  apply = pkgs.writers.writePython3Bin "musicat-apply-settings" {
    libraries = [ pkgs.python3Packages.tomlkit ];
    flakeIgnore = [ "E501" ];
  } (builtins.readFile ./apply-settings.py);
  # A launch as a named instance skips the merge, while activation always merges into the
  # person's own settings, whatever MUSICAT_INSTANCE the switch inherited.
  merge = "${apply}/bin/musicat-apply-settings ${generated} ${package}";
  activate = "${apply}/bin/musicat-apply-settings --activation ${generated} ${package}";
  alsaPluginDir = pkgs.symlinkJoin {
    name = "musicat-alsa-plugins";
    paths = [
      "${pkgs.pipewire}/lib/alsa-lib"
      "${pkgs.alsa-plugins}/lib/alsa-lib"
    ];
  };
  # The wrapper runs under `bash -e`, so a settings merge that fails still lets Musicat start.
  wrapped = pkgs.symlinkJoin {
    name = "musicat";
    paths = [ package ];
    nativeBuildInputs = [ pkgs.makeWrapper ];
    postBuild = ''
      rm -f $out/bin/musicat
      makeWrapper ${lib.getExe package} $out/bin/musicat \
        ${lib.optionalString pkgs.stdenv.hostPlatform.isLinux "--set ALSA_PLUGIN_DIR ${alsaPluginDir}"} \
        ${lib.optionalString (settings != { }) "--run ${lib.escapeShellArg "${merge} || true"}"}
    '';
  };
in
{
  package = wrapped;
  inherit activate merge warnings;
}
