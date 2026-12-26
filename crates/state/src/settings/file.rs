//! How `settings.toml` lays the values out. The file keeps only what differs from the defaults,
//! grouped into commented tables, and a save edits the document already on disk rather than
//! writing a new one, so whatever the user wrote around the values stays.
//!
//! [`Values`] keeps the flat shape an older Musicat saved in `settings.json`, so its readers stay
//! as lenient as they were. [`PLACES`] says where each of its keys sits in the file.

use serde_json::{Map, Value as Json};
use toml_edit::{
    Array, ArrayOfTables, Document, DocumentMut, InlineTable, Item, Table, TableLike, Value,
};

use super::Values;

/// The comment every settings file starts with.
pub(super) const HEADER: &str = "\
# Musicat keeps only the settings that differ from their defaults here.
# Delete a line to put that setting back to its default.
";

/// How many characters a list may take on one line before each item gets a line of its own.
const LONG_LIST: usize = 60;

/// One table of the file and the comment above it. An open table is a map whose keys are
/// whatever the user put there, such as shortcut ids, rather than fixed settings.
struct Section {
    table: &'static str,
    comment: &'static str,
    open: bool,
}

/// One step from the root of the file down to a nested value: a key of a table, or the place
/// of a table in an array of tables, such as one equalizer profile.
#[derive(Clone, Copy, Debug)]
enum Step<'a> {
    Key(&'a str),
    Index(usize),
}

/// Every table in the order a new file lists them.
const SECTIONS: &[Section] = &[
    Section {
        table: "general",
        comment: "Language, the first screen and how Musicat sits on the desktop",
        open: false,
    },
    Section {
        table: "updates",
        comment: "How new releases are found and installed",
        open: false,
    },
    Section {
        table: "account",
        comment: "What this device shares with your Musicat account",
        open: false,
    },
    Section {
        table: "youtube",
        comment: "The YouTube account connected beside your Musicat account",
        open: false,
    },
    Section {
        table: "appearance",
        comment: "Theme, icons and the shape of the interface",
        open: false,
    },
    Section {
        table: "window",
        comment: "The window frame and its controls",
        open: false,
    },
    Section {
        table: "motion",
        comment: "Animation and frame rate",
        open: false,
    },
    Section {
        table: "player_bar",
        comment: "The player bar",
        open: false,
    },
    Section {
        table: "visualizer",
        comment: "The visualizer",
        open: false,
    },
    Section {
        table: "playback",
        comment: "How tracks play",
        open: false,
    },
    Section {
        table: "output",
        comment: "The sound device and how it is opened",
        open: false,
    },
    Section {
        table: "equalizer",
        comment: "The equalizer, its profiles and the sound each output plays",
        open: false,
    },
    Section {
        table: "library",
        comment: "Local folders, offline mode and the tracks kept after they play",
        open: false,
    },
    Section {
        table: "search",
        comment: "What a search asks besides Musicat",
        open: false,
    },
    Section {
        table: "services",
        comment: "The services picked on the streaming services page, by kind",
        open: true,
    },
    Section {
        table: "subsonic",
        comment: "What Subsonic servers are asked to send",
        open: false,
    },
    Section {
        table: "lyrics",
        comment: "Where lyrics come from and how they show",
        open: false,
    },
    Section {
        table: "cast",
        comment: "Casting to other devices",
        open: false,
    },
    Section {
        table: "discord",
        comment: "The Discord status",
        open: false,
    },
    Section {
        table: "scrobbling",
        comment: "Scrobbling to Last.fm, ListenBrainz and the rest",
        open: false,
    },
    Section {
        table: "sidebar",
        comment: "Sidebar rows an older Musicat hid or added, used until the panels are arranged",
        open: false,
    },
    Section {
        table: "panels",
        comment: "What every slot of the title bar, the sidebar and the player bar holds",
        open: true,
    },
    Section {
        table: "keybinds",
        comment: "Keys chosen for shortcuts, by shortcut id. An empty list leaves one without a key",
        open: true,
    },
];

/// Where each key of [`Values`] lives in the file, as serde names it, with the keys of the
/// appearance block under `appearance.`. The place is `table.key`, or a bare table name for an
/// open table that holds the whole value. Keys only one platform has are listed too, and so are
/// the keys of the window's background picture, so a build that has it keeps them.
const PLACES: &[(&str, &str)] = &[
    ("language", "general.language"),
    ("font", "general.font"),
    ("startup", "general.startup"),
    ("adaptive_menu", "general.adaptive_menu"),
    ("read_ahead", "general.read_ahead"),
    ("stay_awake", "general.stay_awake"),
    (
        "now_playing_on_file_open",
        "general.now_playing_on_file_open",
    ),
    ("taskbar_progress", "general.taskbar_progress"),
    ("launch_at_login", "general.launch_at_login"),
    ("close_to_tray", "general.close_to_tray"),
    ("tray_icon", "general.tray_icon"),
    ("silenced_requirements", "general.silenced_requirements"),
    ("check_updates", "updates.check"),
    ("auto_update", "updates.install"),
    ("update_channel", "updates.channel"),
    ("playback_sync", "account.sync_playback"),
    ("linked_library", "youtube.show_library"),
    ("linked_sign_out", "youtube.sign_out_with_musicat"),
    ("appearance.theme", "appearance.theme"),
    ("appearance.adaptive_theme", "appearance.adaptive_theme"),
    ("appearance.ambient", "appearance.ambient"),
    ("appearance.ambient_motion", "appearance.ambient_motion"),
    ("appearance.icons", "appearance.icons"),
    ("appearance.rounding", "appearance.rounding"),
    ("appearance.row_size", "appearance.row_size"),
    ("appearance.page_width", "appearance.page_width"),
    ("appearance.interface_scale", "appearance.interface_scale"),
    ("appearance.font_size", "appearance.font_size"),
    ("appearance.blur", "appearance.blur"),
    ("appearance.backdrops", "appearance.backdrops"),
    (
        "appearance.fullscreen_controls_autohide",
        "appearance.fullscreen_controls_autohide",
    ),
    ("appearance.theme_overrides", "appearance.theme_overrides"),
    ("appearance.transparent", "window.transparent"),
    ("appearance.transparency", "window.transparency"),
    ("appearance.background_image", "window.background_image"),
    (
        "appearance.background_image_transparency",
        "window.background_image_transparency",
    ),
    ("appearance.blur_window", "window.blur"),
    (
        "appearance.server_side_decorations",
        "window.server_side_decorations",
    ),
    ("appearance.window_rounding", "window.rounding"),
    ("appearance.window_controls", "window.controls"),
    ("appearance.controls_on_left", "window.controls_on_left"),
    ("appearance.traffic_light_controls", "window.traffic_lights"),
    (
        "appearance.traffic_light_reversed",
        "window.traffic_lights_reversed",
    ),
    ("appearance.os_fullscreen", "window.os_fullscreen"),
    ("appearance.reduce_motion", "motion.reduce"),
    ("appearance.motion_pace", "motion.pace"),
    ("appearance.battery_saver", "motion.battery_saver"),
    ("appearance.frame_cap", "motion.frame_cap"),
    ("appearance.player_bar_layout", "player_bar.layout"),
    ("appearance.player_bar_island", "player_bar.island"),
    (
        "appearance.player_bar_island_page",
        "player_bar.island_page",
    ),
    (
        "appearance.player_bar_transparent",
        "player_bar.transparent",
    ),
    ("appearance.player_bar_time_left", "player_bar.time_left"),
    ("appearance.visualizer", "visualizer.enabled"),
    ("appearance.visualizer_style", "visualizer.style"),
    ("appearance.visualizer_absolute", "visualizer.absolute"),
    ("appearance.visualizer_screens", "visualizer.screens"),
    ("normalisation", "playback.normalisation"),
    ("gapless", "playback.gapless"),
    ("sponsorblock", "playback.sponsorblock"),
    ("skip_ai_music", "playback.skip_ai_music"),
    ("include_music_videos", "playback.music_videos"),
    ("stream_quality", "playback.stream_quality"),
    ("output_device", "output.device"),
    ("output_rate", "output.rate"),
    ("output_buffer", "output.buffer"),
    ("output_match_rate", "output.match_rate"),
    ("equalizer", "equalizer.enabled"),
    ("equalizer_limiter", "equalizer.limiter"),
    ("equalizer_advanced", "equalizer.advanced"),
    ("equalizer_bass", "equalizer.bass"),
    ("equalizer_treble", "equalizer.treble"),
    ("equalizer_profile", "equalizer.profile"),
    ("equalizer_profiles", "equalizer.profiles"),
    ("equalizer_rules", "equalizer.rules"),
    ("local_folders", "library.folders"),
    ("offline_mode", "library.offline"),
    ("keep_tracks", "library.keep_tracks"),
    ("cache_gb", "library.cache_gb"),
    ("include_soundcloud", "search.soundcloud"),
    ("sources", "services"),
    ("subsonic_format", "subsonic.format"),
    ("subsonic_bitrate", "subsonic.bitrate"),
    ("lyrics_enabled", "lyrics.enabled"),
    ("lyrics_providers", "lyrics.sources"),
    ("lyrics_provider_priority", "lyrics.priority"),
    ("lyrics_prefer_word_synced", "lyrics.prefer_word_synced"),
    ("lyrics_for_local_files", "lyrics.local_files"),
    ("karaoke_lyrics", "lyrics.karaoke"),
    ("blur_lyrics", "lyrics.blur"),
    ("scroll_plain_lyrics", "lyrics.scroll_plain"),
    ("romanized_lyrics", "lyrics.romanized"),
    ("panel_lyrics_scale", "lyrics.panel_scale"),
    ("fullscreen_lyrics_scale", "lyrics.fullscreen_scale"),
    ("romanization_scripts", "lyrics.romanization"),
    ("spotify_connect", "cast.youtube"),
    ("discord_presence", "discord.presence"),
    ("discord_name", "discord.name"),
    ("discord_display", "discord.display"),
    ("discord_show_paused", "discord.show_paused"),
    ("discord_badge", "discord.badge"),
    ("discord_without_details", "discord.without_details"),
    ("discord_show_album", "discord.show_album"),
    ("discord_provider_button", "discord.provider_button"),
    ("artwork_for_local_files", "discord.local_artwork"),
    ("discord_upload_covers", "discord.upload_covers"),
    ("discord_cover_official", "discord.cover_official"),
    ("discord_cover_server", "discord.cover_server"),
    ("scrobbling_off", "scrobbling.off"),
    ("unscrobbled", "scrobbling.skip_providers"),
    ("scrobble_percent", "scrobbling.percent"),
    ("scrobble_four_minutes", "scrobbling.four_minutes"),
    ("hidden_nav", "sidebar.hidden"),
    ("added_nav", "sidebar.added"),
    ("panels", "panels"),
    ("keybinds", "keybinds"),
];

/// Keys of [`Values`] the file leaves out. Each only mattered while reading an older
/// `settings.json`, which the move to `settings.toml` settles once, or is no longer read.
const LEFT_OUT: &[&str] = &[
    "provider",
    "outside_search",
    "local_lyrics_offered",
    "musicat_lyrics_offered",
    "musicat_levels_offered",
];

/// Whether the file leaves `key` of [`Values`] out.
pub(super) fn left_out(key: &str) -> bool {
    LEFT_OUT.contains(&key)
}

/// Reads a settings file into values that still need settling. A file that does not parse, holds
/// a value of the wrong kind or writes one of its tables as something else gives the line to fix.
pub(super) fn read(text: &str) -> Result<Values, usize> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let document = Document::parse(text).map_err(|error| line(text, error.span()))?;
    let root = document.as_table();
    if let Some((key, item)) = misshapen(root) {
        return Err(line(text, key.span().or_else(|| item.span())));
    }
    serde_json::from_value(flatten(&table_json(root))).map_err(|_| culprit(text, root))
}

/// The text of a settings file, or the line of the first byte that is not UTF-8, which TOML
/// does not allow.
pub(super) fn text(bytes: &[u8]) -> Result<&str, usize> {
    std::str::from_utf8(bytes).map_err(|error| {
        bytes[..error.valid_up_to()]
            .iter()
            .filter(|byte| **byte == b'\n')
            .count()
            + 1
    })
}

/// Reads the bytes of a settings file, like [`read`].
pub(super) fn read_bytes(bytes: &[u8]) -> Result<Values, usize> {
    read(text(bytes)?)
}

/// The keys of a settings file that hold no setting, as `table.key`, for the log to name. A
/// misspelt key is otherwise ignored without a word.
pub(super) fn unknown(text: &str) -> Vec<String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Ok(document) = Document::parse(text) else {
        return Vec::new();
    };
    let mut unknown = Vec::new();
    for (key, item) in document.as_table().iter() {
        let section = SECTIONS.iter().find(|section| section.table == key);
        match (section, item.as_table_like()) {
            (None, _) => unknown.push(key.to_owned()),
            (Some(section), Some(table)) if !section.open => unknown.extend(
                table
                    .iter()
                    .filter(|(inner, _)| !placed(key, inner))
                    .map(|(inner, _)| format!("{key}.{inner}")),
            ),
            (Some(_), _) => {}
        }
    }
    unknown
}

/// The file for `values`, written over `previous`, the text last read or written. A value set
/// back to its default leaves the file and a table left empty goes with it, unless an empty open
/// table is itself the setting, as an empty `[panels]` is. Whatever still reads
/// as it did stays where it is with its comments, even a default the user wrote out. Values that
/// cannot be written, such as a path that is not UTF-8, fail the write and leave the file as it
/// is.
pub(super) fn write(values: &Values, previous: &str) -> serde_json::Result<String> {
    let all = nest(&json(values)?);
    let default = nest(&json(&Values::default().settled())?);
    let previous = previous.strip_prefix('\u{feff}').unwrap_or(previous);
    let body = previous.strip_prefix(HEADER).unwrap_or(previous);
    let mut document = body.parse::<DocumentMut>().unwrap_or_default();

    for (position, section) in SECTIONS.iter().enumerate() {
        let now = &all[section.table];
        let defaults = &default[section.table];
        let wanted = wanted(now, defaults);
        // an open table set empty reads differently from one left out, as `panels` does
        let empty = section.open && now.as_object().is_some_and(Map::is_empty) && now != defaults;
        let root = document.as_table_mut();
        if let Some(item) = root.get_mut(section.table)
            && item.is_inline_table()
            && let Ok(table) = std::mem::take(item).into_table()
        {
            *item = Item::Table(table);
        }
        let held = root.get(section.table).is_some_and(Item::is_table);
        if wanted.is_empty() && !held && !empty {
            root.remove(section.table);
            continue;
        }
        if !held {
            let mut table = Table::new();
            table
                .decor_mut()
                .set_prefix(format!("\n# {}\n", section.comment));
            root.insert(section.table, Item::Table(table));
        }
        let Some(table) = root.get_mut(section.table).and_then(Item::as_table_mut) else {
            continue;
        };
        let changed: Vec<&str> = wanted.iter().map(|(key, _)| key.as_str()).collect();
        // a setting this build has no field for, such as one only another platform has, is left
        // for the build that reads it
        let owned = |key: &str, item: &Item| {
            section.open
                || (placed(section.table, key)
                    && (now.get(key).is_some() || reads(section.table, key, item)))
        };
        let path = [Step::Key(section.table)];
        prune(table, now, &all, &path, &owned, &changed);
        for (key, item) in wanted {
            match table.get_mut(&key) {
                Some(held) => merge(
                    held,
                    item,
                    &now[&key],
                    &all,
                    &[Step::Key(section.table), Step::Key(&key)],
                ),
                None => _ = table.insert(&key, item),
            }
        }
        if table.is_empty() && !empty {
            root.remove(section.table);
            continue;
        }
        place(table, position as isize);
    }

    let body = document.to_string();
    let body = body.trim_start_matches('\n');
    Ok(match body.trim().is_empty() {
        true => HEADER.to_owned(),
        false => format!("{HEADER}\n{body}"),
    })
}

/// `values` as the JSON object serde writes. It goes through text so an `f32` keeps its short
/// form rather than widening to a long `f64`.
pub(super) fn json(values: &impl serde::Serialize) -> serde_json::Result<Json> {
    serde_json::from_slice(&serde_json::to_vec(values)?)
}

/// The first fixed table of the file written as something other than a table, such as
/// `search = false` or `[[playback]]`. Read as it stands, every setting it holds would quietly
/// fall back to its default.
fn misshapen(root: &Table) -> Option<(&toml_edit::Key, &Item)> {
    SECTIONS
        .iter()
        .filter(|section| !section.open)
        .filter_map(|section| root.get_key_value(section.table))
        .find(|(_, item)| item.as_table_like().is_none())
}

/// Whether this build reads `item`, held under `key` of `table`, as anything but the default. A
/// setting it has no field for, such as one only another platform or a newer Musicat has, never
/// does.
fn reads(table: &str, key: &str, item: &Item) -> bool {
    let read = |nested: Json| {
        serde_json::from_value::<Values>(flatten(&nested))
            .ok()
            .and_then(|values| json(&values).ok())
    };
    let alone = read(serde_json::json!({ table: { key: item_json(item) } }));
    alone.is_none() || alone != read(Json::Object(Map::new()))
}

/// Whether `key` is a fixed setting of `table`.
fn placed(table: &str, key: &str) -> bool {
    PLACES
        .iter()
        .any(|(_, place)| place.split_once('.') == Some((table, key)))
}

/// The JSON of [`Values`] laid out in the tables of the file. A key with no place is left out.
fn nest(flat: &Json) -> Json {
    let mut nested = Map::new();
    for (from, to) in PLACES {
        let Some(value) = lookup(flat, from) else {
            continue;
        };
        match to.split_once('.') {
            None => _ = nested.insert((*to).to_owned(), value.clone()),
            Some((table, key)) => {
                let table = nested
                    .entry(table.to_owned())
                    .or_insert_with(|| Json::Object(Map::new()));
                if let Json::Object(table) = table {
                    table.insert(key.to_owned(), value.clone());
                }
            }
        }
    }
    Json::Object(nested)
}

/// The tables of the file back in the shape [`Values`] reads. What has no place is left out.
fn flatten(nested: &Json) -> Json {
    let mut flat = Map::new();
    for (to, from) in PLACES {
        let Some(value) = lookup(nested, from) else {
            continue;
        };
        match to.split_once('.') {
            None => _ = flat.insert((*to).to_owned(), value.clone()),
            Some((block, key)) => {
                let block = flat
                    .entry(block.to_owned())
                    .or_insert_with(|| Json::Object(Map::new()));
                if let Json::Object(block) = block {
                    block.insert(key.to_owned(), value.clone());
                }
            }
        }
    }
    Json::Object(flat)
}

/// The value at a dotted `path` of at most two keys.
fn lookup<'a>(value: &'a Json, path: &str) -> Option<&'a Json> {
    match path.split_once('.') {
        None => value.get(path),
        Some((outer, inner)) => value.get(outer)?.get(inner),
    }
}

/// The keys a table should hold and their items: what of `now` differs from `default`.
fn wanted(now: &Json, default: &Json) -> Vec<(String, Item)> {
    match sparse(now, default) {
        Some(Json::Object(fields)) => fields
            .iter()
            .filter_map(|(key, value)| Some((key.clone(), item(value)?)))
            .collect(),
        _ => Vec::new(),
    }
}

/// What of `now` differs from `default`. Objects with the same keys keep only the keys that
/// differ, so one changed field of a nested setting is all the file shows.
fn sparse(now: &Json, default: &Json) -> Option<Json> {
    if now == default {
        return None;
    }
    match (now, default) {
        (Json::Object(now), Json::Object(default))
            if default.keys().all(|key| now.contains_key(key)) =>
        {
            let changed: Map<String, Json> = now
                .iter()
                .filter_map(|(key, value)| {
                    let value = sparse(value, default.get(key).unwrap_or(&Json::Null))?;
                    Some((key.clone(), value))
                })
                .collect();
            (!changed.is_empty()).then_some(Json::Object(changed))
        }
        _ => Some(now.clone()),
    }
}

/// Replaces `held` with `new`, the changed part of `now`, keeping the comments around a value
/// and the keys of a table that still read as `now` does, and leaving a value that already reads
/// the same untouched. A table the user wrote inline stays inline, and each table of an array of
/// tables, such as an equalizer profile, keeps the keys only a newer Musicat has. `all` is every
/// value as the file lays them out and `path` the steps down to `held`, for [`owned_within`].
fn merge(held: &mut Item, new: Item, now: &Json, all: &Json, path: &[Step]) {
    if same(&item_json(held), &item_json(&new)) {
        return;
    }
    // a list of tables nested in a setting comes as a list of inline tables, which goes where
    // the user wrote an array of tables as one too
    let new = match held.is_array_of_tables() {
        true => as_tables(new),
        false => new,
    };
    let new = match (&mut *held, new) {
        // a list that only grew keeps its tables in place, so each keeps what this build skips;
        // one that shrank cannot say which table went, so it is written anew
        (Item::ArrayOfTables(tables), Item::ArrayOfTables(new)) if new.len() >= tables.len() => {
            for (index, new) in new.into_iter().enumerate() {
                let path = [path, &[Step::Index(index)]].concat();
                match tables.get_mut(index) {
                    Some(table) => merge_table(table, new, &now[index], all, &path, false),
                    None => tables.push(new),
                }
            }
            return;
        }
        (held, Item::Table(new)) if held.is_table_like() => {
            let inline = held.is_inline_table();
            if let Some(held) = held.as_table_like_mut() {
                merge_table(held, new, now, all, path, inline);
            }
            return;
        }
        (_, new) => new,
    };
    // a value stays a value, since it may sit inside an inline table, which holds no other kind
    match (held, new) {
        (Item::Value(held), new) => {
            if let Ok(mut new) = new.into_value() {
                *new.decor_mut() = held.decor().clone();
                *held = new;
            }
        }
        (held, new) => *held = new,
    }
}

/// `item` as an array of tables when it is a list of inline tables, or as it is. An empty list
/// stays a list, since an empty array of tables writes nothing at all.
fn as_tables(item: Item) -> Item {
    let Item::Value(Value::Array(items)) = item else {
        return item;
    };
    if items.is_empty() || !items.iter().all(Value::is_inline_table) {
        return Item::Value(Value::Array(items));
    }
    let mut tables = ArrayOfTables::new();
    for item in items {
        if let Value::InlineTable(table) = item {
            tables.push(table.into_table());
        }
    }
    Item::ArrayOfTables(tables)
}

/// Merges the table `new` into `held` as [`merge`] does: the keys this build owns follow `now`,
/// and any other key stays with its comments. `inline` says the user wrote `held` on one line.
fn merge_table(
    held: &mut dyn TableLike,
    new: Table,
    now: &Json,
    all: &Json,
    path: &[Step],
    inline: bool,
) {
    let changed: Vec<&str> = new.iter().map(|(key, _)| key).collect();
    let owned = |key: &str, item: &Item| owned_within(now, all, path, key, item);
    prune(held, now, all, path, &owned, &changed);
    for (key, item) in new {
        let inner_path = [path, &[Step::Key(key.as_str())]].concat();
        match held.get_mut(&key) {
            Some(inner) => merge(inner, item, &now[&key], all, &inner_path),
            None => _ = held.insert(&key, item),
        }
    }
    // an inline table holds no comments, so spacing its keys evenly again after one is added or
    // taken away loses nothing and leaves no stray space
    if inline {
        held.fmt();
    }
}

/// Removes the keys of `table` that `owned` claims and that no longer read as `now`, apart from
/// those in `changed`, which a merge rewrites. A table under such a key, inline or not, loses
/// only its stale keys, as [`owned_within`] tells them, and goes once none are left. `all` is
/// every value as the file lays them out and `path` the keys down to `table`.
fn prune(
    table: &mut dyn TableLike,
    now: &Json,
    all: &Json,
    path: &[Step],
    owned: &dyn Fn(&str, &Item) -> bool,
    changed: &[&str],
) {
    let keys: Vec<String> = table.iter().map(|(key, _)| key.to_owned()).collect();
    for key in keys {
        if changed.contains(&key.as_str()) {
            continue;
        }
        let Some(item) = table.get_mut(&key) else {
            continue;
        };
        if !owned(&key, item) {
            continue;
        }
        let inline = item.is_inline_table();
        let stale = match item.as_table_like_mut() {
            Some(inner) => {
                let before = inner.len();
                let now = &now[&key];
                let path = [path, &[Step::Key(key.as_str())]].concat();
                let owned = |key: &str, item: &Item| owned_within(now, all, &path, key, item);
                prune(inner, now, all, &path, &owned, &[]);
                if inline && inner.len() != before {
                    inner.fmt();
                }
                inner.is_empty()
            }
            None => !agrees(&item_json(item), &now[&key]),
        };
        if stale {
            table.remove(&key);
        }
    }
}

/// Whether `key` of a table nested in a setting, under `path`, belongs to this build: it holds a
/// value of `now`, as every field of a fixed setting does, or this build reads it, as it does an
/// entry of a map. A field only a newer Musicat has does neither, so a save leaves it and its
/// comments for the build that reads it.
fn owned_within(now: &Json, all: &Json, path: &[Step], key: &str, item: &Item) -> bool {
    now.get(key).is_some() || reads_within(all, path, key, item)
}

/// Whether this build reads `item` under `key` at `path` of `all`, every value as the file lays
/// them out, as anything but what `all` reads as. Like [`reads`], an item that keeps the values
/// from reading counts as read, so a value of the wrong kind still goes.
fn reads_within(all: &Json, path: &[Step], key: &str, item: &Item) -> bool {
    let read = |nested: &Json| {
        serde_json::from_value::<Values>(flatten(nested))
            .ok()
            .and_then(|values| json(&values).ok())
    };
    let mut with = all.clone();
    let mut slot = &mut with;
    for step in path {
        slot = match (slot, step) {
            (Json::Object(fields), Step::Key(key)) => fields
                .entry(*key)
                .or_insert_with(|| Json::Object(Map::new())),
            (Json::Array(items), Step::Index(index)) => match items.get_mut(*index) {
                Some(item) => item,
                None => return true,
            },
            _ => return true,
        };
    }
    let Json::Object(fields) = slot else {
        return true;
    };
    fields.insert(key.to_owned(), item_json(item));
    let with = read(&with);
    with.is_none() || with != read(all)
}

/// Whether what the file holds still reads as `now`. A table the file spells out only in part
/// agrees when each key it does hold agrees, and a list when each of its items agrees.
fn agrees(held: &Json, now: &Json) -> bool {
    match (held, now) {
        (Json::Object(held), Json::Object(now)) => held
            .iter()
            .all(|(key, value)| agrees(value, now.get(key).unwrap_or(&Json::Null))),
        (Json::Array(held), Json::Array(now)) => {
            held.len() == now.len() && held.iter().zip(now).all(|(held, now)| agrees(held, now))
        }
        _ => same(held, now),
    }
}

/// Whether two values are equal, taking a whole number the user wrote, such as `font_size = 14`,
/// as the same as the float a setting holds.
fn same(left: &Json, right: &Json) -> bool {
    match (left, right) {
        (Json::Number(left), Json::Number(right)) => left.as_f64() == right.as_f64(),
        (Json::Array(left), Json::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| same(left, right))
        }
        (Json::Object(left), Json::Object(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .all(|(key, value)| right.get(key).is_some_and(|other| same(value, other)))
        }
        _ => left == right,
    }
}

/// Puts `table` and every table nested in it at `position`, so the file lists sections in the
/// order of `SECTIONS` and a nested table right under its parent.
fn place(table: &mut Table, position: isize) {
    table.set_position(Some(position));
    for (_, item) in table.iter_mut() {
        match item {
            Item::Table(inner) => place(inner, position),
            Item::ArrayOfTables(tables) => {
                for inner in tables.iter_mut() {
                    place(inner, position);
                }
            }
            _ => {}
        }
    }
}

/// The line of the first value that keeps the file from reading as settings, found by reading
/// each one alone.
fn culprit(text: &str, root: &Table) -> usize {
    let fails = |value: Json| serde_json::from_value::<Values>(flatten(&value)).is_err();
    for (key, item) in root.iter() {
        let Some(table) = item.as_table_like() else {
            if fails(serde_json::json!({ key: item_json(item) })) {
                return line(
                    text,
                    root.get_key_value(key).and_then(|(key, _)| key.span()),
                );
            }
            continue;
        };
        if fails(serde_json::json!({ key: item_json(item) })) {
            for (inner, value) in table.iter() {
                if fails(serde_json::json!({ key: { inner: item_json(value) } })) {
                    let span = table
                        .get_key_value(inner)
                        .and_then(|(inner, _)| inner.span());
                    return line(text, span);
                }
            }
            return line(
                text,
                root.get_key_value(key).and_then(|(key, _)| key.span()),
            );
        }
    }
    1
}

/// The line `span` starts on, counting from one.
fn line(text: &str, span: Option<std::ops::Range<usize>>) -> usize {
    let start = span.map_or(0, |span| span.start.min(text.len()));
    text.as_bytes()[..start]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        + 1
}

/// A setting as a TOML item. An object becomes a table of its own and a list of objects an
/// array of tables, so neither crowds one line.
fn item(value: &Json) -> Option<Item> {
    match value {
        Json::Object(fields) => {
            let mut table = Table::new();
            for (key, value) in fields {
                if let Some(value) = list(value) {
                    table.insert(key, Item::Value(value));
                }
            }
            Some(Item::Table(table))
        }
        Json::Array(items) if !items.is_empty() && items.iter().all(Json::is_object) => {
            let mut tables = ArrayOfTables::new();
            for item in items {
                if let Some(Item::Table(table)) = self::item(item) {
                    tables.push(table);
                }
            }
            Some(Item::ArrayOfTables(tables))
        }
        value => list(value).map(Item::Value),
    }
}

/// A JSON value as a TOML one, with a long list spread over a line per item.
fn list(value: &Json) -> Option<Value> {
    let mut value = self::value(value)?;
    if let Value::Array(items) = &mut value
        && items.to_string().len() > LONG_LIST
    {
        for item in items.iter_mut() {
            item.decor_mut().set_prefix("\n    ");
            item.decor_mut().set_suffix("");
        }
        items.set_trailing_comma(true);
        items.set_trailing("\n");
    }
    Some(value)
}

/// A JSON value as a TOML one. TOML has no null, so a null is left out.
fn value(value: &Json) -> Option<Value> {
    Some(match value {
        Json::Null => return None,
        Json::Bool(flag) => Value::from(*flag),
        Json::Number(number) => match number.as_i64() {
            Some(integer) => Value::from(integer),
            None => Value::from(number.as_f64()?),
        },
        Json::String(text) => Value::from(text.as_str()),
        Json::Array(items) => Value::Array(items.iter().filter_map(self::value).collect::<Array>()),
        Json::Object(fields) => Value::InlineTable(
            fields
                .iter()
                .filter_map(|(key, value)| Some((key.clone(), self::value(value)?)))
                .collect::<InlineTable>(),
        ),
    })
}

fn item_json(item: &Item) -> Json {
    match item {
        Item::None => Json::Null,
        Item::Value(value) => value_json(value),
        Item::Table(table) => table_json(table),
        Item::ArrayOfTables(tables) => Json::Array(tables.iter().map(table_json).collect()),
    }
}

fn table_json(table: &Table) -> Json {
    Json::Object(
        table
            .iter()
            .map(|(key, item)| (key.to_owned(), item_json(item)))
            .collect(),
    )
}

fn value_json(value: &Value) -> Json {
    match value {
        Value::String(text) => Json::String(text.value().clone()),
        Value::Integer(integer) => Json::from(*integer.value()),
        Value::Float(float) => serde_json::Number::from_f64(*float.value())
            .map(Json::Number)
            .unwrap_or(Json::Null),
        Value::Boolean(flag) => Json::Bool(*flag.value()),
        Value::Datetime(datetime) => Json::String(datetime.value().to_string()),
        Value::Array(items) => Json::Array(items.iter().map(value_json).collect()),
        Value::InlineTable(fields) => Json::Object(
            fields
                .iter()
                .map(|(key, value)| (key.to_owned(), value_json(value)))
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// The key of [`Values`] that holds the appearance block, whose own keys spread over several
    /// tables of the file.
    const APPEARANCE: &str = "appearance";

    /// Values with every optional and list setting filled, so each key serde can write shows.
    fn filled() -> Values {
        serde_json::from_str(
            r#"{
                "provider": "youtube",
                "output_device": "speakers",
                "output_rate": 48000,
                "output_buffer": 512,
                "subsonic_format": "opus",
                "subsonic_bitrate": 192,
                "local_folders": ["/music"],
                "hidden_nav": ["songs"],
                "added_nav": ["radio"],
                "panels": {"sidebar": ["home"]},
                "silenced_requirements": ["web-engine"],
                "scrobbling_off": ["lastfm"],
                "unscrobbled": ["youtube"],
                "keybinds": {"play-pause": ["space"]},
                "sources": {"soundcloud": false},
                "equalizer_rules": [{"output": "other", "preset": "rock"}]
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn default_settings_write_only_the_header() {
        assert_eq!(write(&Values::default().settled(), "").unwrap(), HEADER);
        assert_eq!(write(&Values::default().settled(), HEADER).unwrap(), HEADER);
    }

    #[test]
    fn every_key_of_values_has_a_place_or_is_left_out() {
        let flat = json(&filled().settled()).unwrap();
        let mut keys = BTreeSet::new();
        for (key, value) in flat.as_object().unwrap() {
            match (key.as_str(), value) {
                (APPEARANCE, Json::Object(block)) => {
                    keys.extend(block.keys().map(|inner| format!("{APPEARANCE}.{inner}")))
                }
                _ => _ = keys.insert(key.clone()),
            }
        }
        let placed: BTreeSet<String> = PLACES.iter().map(|(from, _)| (*from).to_owned()).collect();
        let missing: Vec<&String> = keys
            .iter()
            .filter(|key| !placed.contains(*key) && !LEFT_OUT.contains(&key.as_str()))
            .collect();
        assert!(missing.is_empty(), "keys with no place: {missing:?}");
    }

    #[test]
    fn every_place_is_one_known_table_and_key() {
        let mut seen = BTreeSet::new();
        for (from, to) in PLACES {
            assert!(seen.insert(*to), "{to} is taken twice");
            assert!(!LEFT_OUT.contains(from), "{from} is placed and left out");
            let table = to.split_once('.').map_or(*to, |(table, _)| table);
            let section = SECTIONS.iter().find(|section| section.table == table);
            let section = section.unwrap_or_else(|| panic!("{to} has no section"));
            assert_eq!(section.open, !to.contains('.'), "{to}");
        }
    }

    #[test]
    fn changed_settings_round_trip_in_their_tables() {
        let mut values = filled().settled();
        values.discord_presence = true;
        values.appearance.font_size = 15.5;
        values.appearance.transparent = true;
        values.appearance.visualizer_screens.set(None, false);
        values.lyrics_providers = vec!["LrcLib".to_owned()];
        values.equalizer_bass = 2.5;
        values.equalizer_limiter = true;
        let text = write(&values, "").unwrap();
        assert!(text.starts_with(HEADER));
        assert!(text.contains("\nlimiter = true\n"), "{text}");
        assert!(text.contains("[discord]\npresence = true"), "{text}");
        assert!(text.contains("[window]\ntransparent = true"), "{text}");
        assert!(
            text.contains("[visualizer.screens]\ncover = false"),
            "{text}"
        );
        assert!(
            text.contains("[keybinds]\nplay-pause = [\"space\"]"),
            "{text}"
        );
        assert!(text.contains("[[equalizer.rules]]"), "{text}");
        assert!(!text.contains("\nprovider"), "{text}");
        let read = read(&text).expect("written settings read back").settled();
        let mut expected = json(&values).unwrap();
        for key in LEFT_OUT {
            expected.as_object_mut().unwrap().remove(*key);
        }
        let mut read = json(&read).unwrap();
        for key in LEFT_OUT {
            read.as_object_mut().unwrap().remove(*key);
        }
        assert_eq!(read, expected);
    }

    #[test]
    fn a_save_keeps_the_users_comments_and_drops_defaults() {
        let previous = "\
[discord]
# shown to friends
presence = true # always
show_paused = true
";
        let mut values = read(previous).unwrap().settled();
        values.discord_show_paused = false;
        values.gapless = false;
        let text = write(&values, previous).unwrap();
        assert!(
            text.contains("# shown to friends\npresence = true # always"),
            "{text}"
        );
        assert!(!text.contains("show_paused"), "{text}");
        assert!(text.contains("[playback]\ngapless = false"), "{text}");
        assert!(
            text.find("[playback]").unwrap() < text.find("[discord]").unwrap(),
            "{text}"
        );
    }

    #[test]
    fn a_list_emptied_leaves_the_file() {
        let previous = "[library]\nfolders = [\"/music\"]\n\n[keybinds]\nplay-pause = []\n";
        let mut values = read(previous).unwrap().settled();
        assert_eq!(values.local_folders.len(), 1);
        assert_eq!(values.keybinds["play-pause"], Vec::<String>::new());
        values.local_folders.clear();
        values.keybinds.clear();
        let text = write(&values, previous).unwrap();
        assert_eq!(text, HEADER);
    }

    #[test]
    fn a_default_the_user_wrote_stays_until_it_changes() {
        let previous = "\
[appearance]
# pinned on purpose
theme = \"dark\"

[lyrics.romanization]
japanese = true
";
        let mut values = read(previous).unwrap().settled();
        values.romanization_scripts.cyrillic = true;
        let text = write(&values, previous).unwrap();
        assert!(
            text.contains("# pinned on purpose\ntheme = \"dark\""),
            "{text}"
        );
        assert!(text.contains("japanese = true\ncyrillic = true"), "{text}");

        values.romanization_scripts.cyrillic = false;
        let text = write(&values, &text).unwrap();
        assert!(
            text.contains("[lyrics.romanization]\njapanese = true\n"),
            "{text}"
        );
        assert!(!text.contains("cyrillic"), "{text}");

        values.appearance.theme = "light".to_owned();
        let previous = write(&values, &text).unwrap();
        values.appearance.theme = "dark".to_owned();
        let text = write(&values, &previous).unwrap();
        assert!(!text.contains("[appearance]"), "{text}");

        let previous = "[appearance]\nfont_size = 14 # mine\n\n[general]\nstartup = \"songs\"\n";
        let mut values = read(previous).unwrap().settled();
        values.startup = "home".to_owned();
        let text = write(&values, previous).unwrap();
        assert!(text.contains("font_size = 14 # mine"), "{text}");

        let previous = "general = { stay_awake = false }\n";
        let values = read(previous).unwrap().settled();
        assert!(!values.stay_awake);
        let text = write(&values, previous).unwrap();
        assert!(text.contains("stay_awake = false"), "{text}");
    }

    #[test]
    fn a_table_written_inline_keeps_its_explicit_defaults_and_comment() {
        let previous = "[lyrics]\nromanization = { japanese = true } # pinned\n";
        let mut values = read(previous).unwrap().settled();
        values.romanization_scripts.cyrillic = true;
        let text = write(&values, previous).unwrap();
        assert!(
            text.contains("romanization = { japanese = true, cyrillic = true } # pinned"),
            "{text}"
        );
        assert!(!text.contains("[lyrics.romanization]"), "{text}");
        assert!(read(&text).unwrap().settled().romanization_scripts.cyrillic);

        values.romanization_scripts.cyrillic = false;
        let text = write(&values, &text).unwrap();
        assert!(
            text.contains("romanization = { japanese = true } # pinned"),
            "{text}"
        );
    }

    #[test]
    fn saving_retires_search_without_resetting_the_layout_or_startup_page() {
        let previous = r#"
[general]
startup = "search"
[sidebar]
hidden = ["search", "songs"]
added = ["settings", "search"]
[panels]
sidebar = ["history", "search", "home"]
title-end = ["quick-search", "future-tool"]
"#;
        let values = read(previous).unwrap().settled();
        let saved = read(&write(&values, previous).unwrap()).unwrap();
        assert_eq!(saved.startup, "search");
        assert_eq!(saved.hidden_nav, ["songs"]);
        assert_eq!(saved.added_nav, ["settings"]);
        let panels = saved.panels.unwrap();
        assert_eq!(panels["sidebar"], ["history", "home"]);
        assert_eq!(panels["title-end"], ["quick-search", "future-tool"]);
    }

    #[test]
    fn panels_set_empty_stay_in_the_file() {
        let previous = "[panels]\n";
        let mut values = read(previous).unwrap().settled();
        assert_eq!(values.panels, Some(Default::default()));
        values.gapless = false;
        let text = write(&values, previous).unwrap();
        assert!(text.contains("[panels]"), "{text}");
        assert_eq!(read(&text).unwrap().settled().panels, values.panels);

        let text = write(&values, "").unwrap();
        assert!(text.contains("[panels]"), "{text}");
        assert_eq!(read(&text).unwrap().settled().panels, values.panels);

        values.panels = None;
        assert!(!write(&values, &text).unwrap().contains("[panels]"));
    }

    #[test]
    fn the_background_picture_sits_in_the_window_table() {
        let flat = serde_json::json!({
            "appearance": {"background_image": "picture.png", "background_image_transparency": 0.4}
        });
        let nested = nest(&flat);
        assert_eq!(nested["window"]["background_image"], "picture.png");
        assert_eq!(nested["window"]["background_image_transparency"], 0.4);
        assert_eq!(flatten(&nested), flat);
        let text =
            "[window]\nbackground_image = \"picture.png\"\nbackground_image_transparency = 0.4\n";
        assert!(unknown(text).is_empty());
        assert!(read(text).is_ok());
    }

    #[test]
    fn a_save_leaves_settings_this_build_has_no_field_for() {
        let previous = "\
[window]
background_image = \"picture.png\"
background_image_transparency = 0.4
traffic_lights = true

[library]
folders = [\"/music\"]
";
        let mut values = read(previous).unwrap().settled();
        values.gapless = false;
        values.local_folders.clear();
        let text = write(&values, previous).unwrap();
        assert!(
            text.contains("background_image = \"picture.png\""),
            "{text}"
        );
        assert!(
            text.contains("background_image_transparency = 0.4"),
            "{text}"
        );
        assert!(text.contains("traffic_lights = true"), "{text}");
        assert!(!text.contains("folders"), "{text}");
        assert!(text.contains("[playback]\ngapless = false"), "{text}");
    }

    #[test]
    fn a_save_leaves_fields_a_newer_musicat_nests_in_a_setting() {
        let previous = "\
[appearance.theme_overrides]
background = \"#000000\"
# only a newer Musicat has this
glow = \"#ffffff\" # kept

[appearance.theme_overrides.extra]
depth = 2
";
        let mut values = read(previous).unwrap().settled();
        values.appearance.theme_overrides.background = Some("#111111".to_owned());
        values.appearance.theme_overrides.foreground = Some("#222222".to_owned());
        let text = write(&values, previous).unwrap();
        assert!(text.contains("background = \"#111111\""), "{text}");
        assert!(text.contains("foreground = \"#222222\""), "{text}");
        assert!(
            text.contains("# only a newer Musicat has this\nglow = \"#ffffff\" # kept"),
            "{text}"
        );
        assert!(text.contains("depth = 2"), "{text}");

        // the setting put back to its default drops the fields this build has, and only those
        values.appearance.theme_overrides = Default::default();
        let text = write(&values, &text).unwrap();
        assert!(!text.contains("background"), "{text}");
        assert!(!text.contains("foreground"), "{text}");
        assert!(text.contains("glow = \"#ffffff\" # kept"), "{text}");
        assert!(text.contains("depth = 2"), "{text}");
        assert_eq!(
            read(&text).unwrap().settled().appearance.theme_overrides,
            Default::default()
        );
    }

    #[test]
    fn a_save_leaves_fields_a_newer_musicat_nests_in_an_inline_setting() {
        let previous = "\
[appearance]
theme_overrides = { background = \"#000000\", glow = \"#ffffff\" }
";
        let mut values = read(previous).unwrap().settled();
        values.appearance.theme_overrides.background = None;
        let text = write(&values, previous).unwrap();
        assert!(text.contains("glow = \"#ffffff\""), "{text}");
        assert!(!text.contains("background"), "{text}");
    }

    #[test]
    fn a_save_leaves_fields_a_newer_musicat_adds_to_an_equalizer_profile() {
        let previous = "\
[[equalizer.profiles]]
name = \"Warm\"
preamp = -2.0
# only a newer Musicat has this
colour = \"amber\"

[[equalizer.profiles.filters]]
kind = \"peak\"
frequency = 100.0
gain = 3.0
q = 1.0
enabled = true
slope = 12
";
        let mut values = read(previous).unwrap().settled();
        values.gapless = false;
        let text = write(&values, previous).unwrap();
        assert!(text.contains("colour = \"amber\""), "{text}");
        assert!(text.contains("# only a newer Musicat has this"), "{text}");
        assert!(text.contains("slope = 12"), "{text}");
        assert!(text.contains("gapless = false"), "{text}");
        assert_eq!(
            json(&read(&text).unwrap().settled().equalizer_profiles).unwrap(),
            json(&values.equalizer_profiles).unwrap()
        );

        // a changed profile and one added after it keep the fields only a newer Musicat has
        let mut changed = json(&values).unwrap();
        let profiles = changed["equalizer_profiles"].as_array_mut().unwrap();
        profiles[0]["name"] = "Warmer".into();
        profiles.push(profiles[0].clone());
        profiles[1]["name"] = "Copy".into();
        let values: Values = serde_json::from_value(changed).unwrap();
        let text = write(&values, &text).unwrap();
        assert!(text.contains("name = \"Warmer\""), "{text}");
        assert!(text.contains("name = \"Copy\""), "{text}");
        assert_eq!(text.matches("colour = \"amber\"").count(), 1, "{text}");
        assert_eq!(text.matches("slope = 12").count(), 1, "{text}");
        assert_eq!(
            json(&read(&text).unwrap().settled().equalizer_profiles).unwrap(),
            json(&values.equalizer_profiles).unwrap()
        );
    }

    #[test]
    fn a_save_still_drops_a_shortcut_taken_away() {
        let previous = "\
[keybinds]
play-pause = [\"space\"]
next = [\"n\"]
";
        let mut values = read(previous).unwrap().settled();
        values.keybinds.remove("next");
        let text = write(&values, previous).unwrap();
        assert!(text.contains("play-pause"), "{text}");
        assert!(!text.contains("next"), "{text}");
    }

    #[test]
    fn a_fixed_table_written_as_something_else_names_its_line() {
        assert_eq!(read("# off\nsearch = false\n").err(), Some(2));
        assert_eq!(
            read("[general]\n\n[[playback]]\ngapless = false\n").err(),
            Some(3)
        );
        assert!(read("[search]\nsoundcloud = false\n").is_ok());
        assert!(read("search = { soundcloud = false }\n").is_ok());
    }

    #[test]
    fn a_wrong_value_names_its_line() {
        assert_eq!(read("[general]\n\nstay_awake = \"yes\"\n").err(), Some(3));
        assert_eq!(read("[general\n").err(), Some(1));
        assert_eq!(text(b"[general]\n\xff").err(), Some(2));
    }

    #[test]
    fn unknown_keys_are_named() {
        let text =
            "[general]\nstay_awake = true\nstay_awke = true\n\n[keybinds]\nmine = []\n\n[extra]\n";
        assert_eq!(unknown(text), ["general.stay_awke", "extra"]);
        assert!(read(text).is_ok());
    }
}
