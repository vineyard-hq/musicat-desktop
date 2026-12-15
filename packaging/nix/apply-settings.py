"""Merges the settings a Nix configuration declares into Musicat's settings.toml.

The file is edited in place rather than written anew, so comments, the order of
tables and every preference the configuration leaves out stay as they were. A
settings.json an older Musicat kept is left for the app to move over first, and
nothing that goes wrong here ever stops Musicat from starting.
"""

import collections.abc
import os
import sys
import tempfile
import tomllib

import tomlkit

FOLDER = "musicat"
SETTINGS = "settings.toml"
LEGACY = "settings.json"
BACKUP = "settings.backup.toml"


def config_home():
    """The folder Musicat keeps its settings in, as the app finds it."""
    xdg = os.environ.get("XDG_CONFIG_HOME", "")
    base = xdg if os.path.isabs(xdg) else os.path.join(os.path.expanduser("~"), ".config")
    return os.path.join(base, FOLDER)


def resolve(path):
    """Where a write to `path` lands, so a linked file is edited where it points."""
    return os.path.realpath(path) if os.path.islink(path) else path


def write(path, text):
    """Replaces `path` with `text` through a synced file beside it, so an interrupted write
    leaves the previous contents intact. Refuses a file made read-only on purpose."""
    target = resolve(path)
    if os.path.exists(target) and not os.access(target, os.W_OK):
        raise PermissionError(f"{target} is read-only")
    folder = os.path.dirname(target) or "."
    os.makedirs(folder, exist_ok=True)
    handle, temporary = tempfile.mkstemp(prefix=".settings-", dir=folder)
    try:
        with os.fdopen(handle, "w", encoding="utf-8", newline="") as file:
            file.write(text)
            file.flush()
            os.fsync(file.fileno())
        os.chmod(temporary, 0o600)
        os.replace(temporary, target)
    except BaseException:
        if os.path.exists(temporary):
            os.unlink(temporary)
        raise


def is_table(item):
    return isinstance(item, collections.abc.MutableMapping)


def plain(item):
    """The Python value of a tomlkit item, to compare with the declared one."""
    return item.unwrap() if hasattr(item, "unwrap") else item


def merge(table, wanted):
    """Sets every key of `wanted` in `table`, descending into tables both hold. A value
    that already reads the same is left untouched, and a replaced value keeps the comment
    at the end of its line."""
    for key, value in wanted.items():
        held = table.get(key)
        if is_table(value) and is_table(held):
            merge(held, value)
            continue
        if held is not None and plain(held) == value:
            continue
        item = tomlkit.item(value)
        trivia = getattr(held, "trivia", None)
        if trivia is not None and trivia.comment and hasattr(item, "trivia"):
            item.trivia.comment_ws = trivia.comment_ws
            item.trivia.comment = trivia.comment
        table[key] = item


def apply(generated, folder):
    """Merges the declared settings in `generated` into the settings file in `folder`."""
    with open(generated, "rb") as file:
        wanted = tomllib.load(file)
    path = os.path.join(folder, SETTINGS)
    target = resolve(path)

    if not os.path.exists(target):
        if os.path.isfile(os.path.join(folder, LEGACY)):
            print(
                f"musicat: {LEGACY} has not moved over to {SETTINGS} yet, "
                "so the Nix settings apply from the launch after Musicat moves it",
                file=sys.stderr,
            )
            return
        write(path, tomlkit.dumps(wanted))
        return

    with open(target, encoding="utf-8", newline="") as file:
        current = file.read()
    try:
        document = tomlkit.parse(current.removeprefix("\ufeff"))
    except Exception:
        print(f"musicat: {target} is not valid TOML, so the Nix settings were not applied", file=sys.stderr)
        return
    merge(document, wanted)
    text = document.as_string()
    if text == current.removeprefix("\ufeff"):
        return
    if not os.access(target, os.W_OK):
        raise PermissionError(f"{target} is read-only")
    write(os.path.join(folder, BACKUP), current)
    write(path, text)


def main():
    folder = config_home()
    try:
        apply(sys.argv[1], folder)
    except Exception as error:
        print(f"musicat: kept {os.path.join(folder, SETTINGS)} as it is, since the Nix settings could not be merged: {error}", file=sys.stderr)


if __name__ == "__main__":
    main()
