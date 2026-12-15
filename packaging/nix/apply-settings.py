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
from contextlib import contextmanager

import tomlkit
from tomlkit.items import InlineTable

FOLDER = "musicat"
# Names the Musicat instance a launch runs as. Any but the person's own keeps its folder apart.
INSTANCE = "MUSICAT_INSTANCE"
OWN_INSTANCE = ("", "default")
SETTINGS = "settings.toml"
LEGACY = "settings.json"
BACKUP = "settings.backup.toml"
# How many times a merge starts over when Musicat saves the file while it runs.
ATTEMPTS = 5


def config_home():
    """The folder Musicat keeps its settings in, as the app finds it."""
    xdg = os.environ.get("XDG_CONFIG_HOME", "")
    base = xdg if os.path.isabs(xdg) else os.path.join(os.path.expanduser("~"), ".config")
    return os.path.join(base, FOLDER)


def named_instance():
    """The instance this launch runs as when it is not the person's own Musicat, whose
    settings.toml lives in a folder of its own, or None."""
    name = os.environ.get(INSTANCE, "").strip()
    return None if name in OWN_INSTANCE else name


def resolve(path):
    """Where a write to `path` lands, so a linked file is edited where it points."""
    return os.path.realpath(path)


@contextmanager
def staged(target, text):
    """Prepare a synced file beside the target, without replacing it until validation."""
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
        yield temporary
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)


def snapshot(path):
    """The bytes of `path`, or None when there is no such file."""
    try:
        with open(path, "rb") as file:
            return file.read()
    except FileNotFoundError:
        return None


def is_table(item):
    return isinstance(item, collections.abc.MutableMapping)


def plain(item):
    """The Python value of a tomlkit item, to compare with the declared one."""
    return item.unwrap() if hasattr(item, "unwrap") else item


def same(left, right):
    """Whether two TOML values are equal and of the same type, so `1` never passes for `true`
    nor `1.0` for `1`, since Musicat refuses a value of the wrong type."""
    if type(left) is not type(right):
        return False
    if isinstance(left, dict):
        return left.keys() == right.keys() and all(same(left[key], right[key]) for key in left)
    if isinstance(left, list):
        return len(left) == len(right) and all(same(a, b) for a, b in zip(left, right))
    return left == right


def merge(table, wanted):
    """Sets every key of `wanted` in `table`, descending into tables both hold. A value
    that already reads the same is left untouched, and a replaced value keeps the comment
    at the end of its line."""
    for key, value in wanted.items():
        held = table.get(key)
        if is_table(value) and is_table(held):
            merge(held, value)
            continue
        if held is not None and same(plain(held), value):
            continue
        item = inline(value) if isinstance(table, InlineTable) else tomlkit.item(value)
        trivia = getattr(held, "trivia", None)
        if trivia is not None and trivia.comment and hasattr(item, "trivia"):
            item.trivia.comment_ws = trivia.comment_ws
            item.trivia.comment = trivia.comment
        table[key] = item


def inline(value):
    """`value` as an item an inline table can hold, which no table under it may be written
    as a section of its own."""
    if isinstance(value, list):
        items = tomlkit.array()
        for inner in value:
            items.append(inline(inner))
        return items
    if not isinstance(value, dict):
        return tomlkit.item(value)
    table = tomlkit.inline_table()
    for key, inner in value.items():
        table[key] = inline(inner)
    return table


@contextmanager
def profile_lock(folder):
    """Share Musicat's directory lock, which survives replacement of both files."""
    if os.name != "posix":
        yield
        return
    import fcntl

    os.makedirs(folder, exist_ok=True)
    descriptor = os.open(folder, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(descriptor, fcntl.LOCK_EX)
        yield
    finally:
        os.close(descriptor)


def apply(generated, folder):
    """Merges the declared settings in `generated` into the settings file in `folder`. A
    running Musicat may save the file meanwhile, so the file is read again before each write,
    and a merge that finds it changed starts over from what Musicat saved."""
    with open(generated, "rb") as file:
        wanted = tomllib.load(file)
    path = os.path.join(folder, SETTINGS)
    with profile_lock(folder):
        for _ in range(ATTEMPTS):
            if merged(wanted, folder, path):
                return
    print(
        f"musicat: {path} kept changing, so the Nix settings apply from the next launch",
        file=sys.stderr,
    )


def merged(wanted, folder, path):
    """One attempt at `apply`. False when the file changed under it, so nothing was written."""
    target = resolve(path)
    raw = snapshot(target)
    if raw is None:
        if os.path.lexists(os.path.join(folder, LEGACY)):
            print(
                f"musicat: {LEGACY} has not moved over to {SETTINGS} yet, "
                "so the Nix settings apply from the launch after Musicat moves it",
                file=sys.stderr,
            )
            return True
        try:
            with staged(target, tomlkit.dumps(wanted)) as new:
                os.link(new, target)
        except FileExistsError:
            return False
        return True

    current = raw.decode("utf-8")
    try:
        document = tomlkit.parse(current.removeprefix("\ufeff"))
    except Exception:
        print(f"musicat: {target} is not valid TOML, so the Nix settings were not applied", file=sys.stderr)
        return True
    merge(document, wanted)
    text = document.as_string()
    if text == current.removeprefix("\ufeff"):
        return True
    if not os.access(target, os.W_OK):
        raise PermissionError(f"{target} is read-only")
    backup_path = os.path.join(folder, BACKUP)
    backup = resolve(backup_path)
    # Distinct hard links are safe because replacement detaches each directory entry.
    if backup == target or (backup.casefold() == target.casefold()
                            and os.path.exists(backup) and os.path.samefile(backup, target)):
        raise ValueError("settings and backup lead to the same file")
    if resolve(path) != target or snapshot(target) != raw:
        return False
    with staged(backup, current) as old, staged(target, text) as new:
        # A retargeted profile must leave the recovery copy intact too.
        if resolve(path) != target or resolve(backup_path) != backup or snapshot(target) != raw:
            return False
        os.replace(old, backup)
        os.replace(new, target)
    return True


def main():
    instance = named_instance()
    if instance is not None:
        print(
            f"musicat: the Nix settings apply only to your own Musicat, not the {instance} instance",
            file=sys.stderr,
        )
        return
    folder = config_home()
    try:
        apply(sys.argv[1], folder)
    except Exception as error:
        print(f"musicat: kept {os.path.join(folder, SETTINGS)} as it is, since the Nix settings could not be merged: {error}", file=sys.stderr)


if __name__ == "__main__":
    main()
