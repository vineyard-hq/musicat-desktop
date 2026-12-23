toast-playlist-created = Playlist created
toast-playlist-no-uploads = This artist has no playable tracks to import
toast-playlist-no-new-songs = No new songs to add
toast-playlist-added-tracks = Added to playlist
toast-playlist-created-partly = { $name } was made, but not every song could be added
toast-playlist-renamed = Playlist renamed
toast-playlist-updated = Playlist updated
toast-playlist-cover-changed = Playlist cover changed
toast-playlist-cover-removed = Playlist cover removed
toast-playlist-cover-update-partly = Playlist details were saved, but the cover could not be updated
toast-playlist-cover-remove-partly = Playlist details were saved, but the cover could not be removed
toast-playlist-reorder-unsupported = This service doesn't let Musicat change a playlist's order
toast-playlist-reorder-ruled = This playlist is sorted by its rules. Change the sort in Smart rules
toast-playlist-ruled = This playlist picks its own songs from its rules
toast-playlist-deleted = Playlist deleted
toast-local-delete-failed = Some track files could not be deleted
toast-local-delete-cleanup-failed = { $count ->
    [one] One deleted track could not be removed from your library and queue
   *[other] { $count } deleted tracks could not be removed from your library and queue
}
toast-playlist-added = Playlist added to your library
toast-playlist-removed = Playlist removed from your library
toast-playlist-visibility = Playlist visibility changed
toast-folder-created = Folder created
toast-folder-renamed = Folder renamed
toast-folder-deleted = Folder deleted
toast-folder-left = Moved out of the folder
toast-track-added = Added to { $name }
toast-track-removed = Removed from { $name }
toast-track-moved = Moved to { $name }
toast-track-removed-unnamed = Removed from the playlist
toast-playlist-drop-partly = { $count ->
    [one] 1 song could not be added to this playlist
   *[other] { $count } songs could not be added to this playlist
}
toast-move-restored = Move failed. The song is back in its original collection, but its position may have changed.
toast-move-unconfirmed = Move failed. Musicat could not confirm the song is in either collection. Check both before trying again.
toast-playlist-add-partly = Some songs could not be added. Check the playlist before trying again.
toast-playlist-failed = That change could not be saved
toast-playlist-conflict = This playlist changed somewhere else, so your change was not saved
toast-playlist-changed-elsewhere = This playlist changed somewhere else
toast-playlist-gone = This playlist no longer exists
toast-playlist-busy = Another change is still running
toast-playlist-quit-pending = Musicat stayed open to finish saving playlist changes. Try quitting again later.
toast-playlist-load-before-removing = Load the full playlist before removing tracks
toast-playlist-signed-out = Sign in to change playlists
toast-guest-refused = Sign in to your { $name } account to do that
toast-playlist-imported = Imported { $name }
toast-playlist-imported-partly = Imported { $name }, leaving out { $count ->
        [one] one song
       *[other] { $count } songs
    } not in your library
toast-playlist-import-empty = None of the songs in { $name } are in your library
toast-playlist-folder-unscanned = { $name } is not one of your music folders
toast-playlist-exported = Playlist exported
toast-file-dialog-failed = Could not open the file dialog
toast-background-image-failed = Could not show that image as the background
toast-queued-track = { $name } added to the queue
toast-next-track = { $name } plays next
toast-last-track = { $name } plays last
toast-queued-album = Album added to the queue
toast-next-album = Album plays next
toast-last-album = Album plays last
toast-queued-playlist = Playlist added to the queue
toast-next-playlist = Playlist plays next
toast-last-playlist = Playlist plays last
toast-queued-artist = Artist added to the queue
toast-next-artist = Artist plays next
toast-last-artist = Artist plays last
toast-queue-failed = That could not be added to the queue
toast-queue-drop-partly = { $count ->
    [one] 1 song could not be added to the queue
   *[other] { $count } songs could not be added to the queue
}
toast-transfer-failed = Could not play on that device
toast-queue-local-elsewhere = Only YouTube Music tracks can be queued while casting
toast-queued-tracks = { $count ->
    [one] { $count } track added to the queue
   *[other] { $count } tracks added to the queue
}
toast-next-tracks = { $count ->
    [one] { $count } track plays next
   *[other] { $count } tracks play next
}
toast-last-tracks = { $count ->
    [one] { $count } track plays last
   *[other] { $count } tracks play last
}
toast-queue-cleared = Queue cleared
toast-queue-removed-track = Removed { $name } from the queue
toast-queue-removed-tracks = { $count ->
    [one] Removed { $count } track from the queue
   *[other] Removed { $count } tracks from the queue
}
toast-sleep-ended = Sleep timer ended
toast-radio-failed = Could not start radio for { $name }
toast-similar-failed = Could not find tracks similar to { $name }
toast-open-failed = Could not open { $name }
toast-open-unsupported = { $name } is not an audio file Musicat can play
toast-open-all-failed = { $count ->
    [one] { $count } file could not be opened
   *[other] { $count } files could not be opened
}
toast-open-some-failed = Some files could not be opened
toast-keys-error = Playback key error
toast-why = Why?
toast-sign-in-to-play = { $name } only streams to a signed-in listener
toast-plan-refused = { $name } only plays music on a paid plan
toast-plan-upgrade = See plans
toast-restore-failed = { $name } could not sign back in, so Musicat carried on without it
toast-sign-out-owner-unverified = Sign-out didn’t finish because Musicat couldn’t verify the saved account. Check keychain access or sign in again to refresh your saved account.
toast-sign-out-storage-failed = Sign-out didn’t finish because Musicat couldn’t save the cleanup request. Check your storage and try again.
toast-download-save-retrying = Musicat couldn’t save your download changes. Check your storage. Musicat will keep trying.
toast-download-clearing = Downloads are being cleared. Try again when cleanup finishes.
toast-download-clear-failed = Musicat couldn’t save the request to remove downloads. Check your storage and try again.
toast-sign-out-failed = { $name } could not be forgotten on this computer, so it may sign back in next time
toast-session-invalidated = Your { $name } session was invalidated
toast-linked-remove-failed = Your { $name } sign-in could not be removed from this computer. Musicat will not use it again
toast-linked-may-return = Your { $name } sign-in could not be removed from this computer and may connect again the next time Musicat starts
toast-linked-removed = Your { $name } sign-in was removed from this computer
toast-linked-stale = { $name } signed this computer out. Sign in again to keep your playlists up to date
toast-linked-reconnect = Sign in again
toast-sign-in = Sign in
toast-track-unplayable = { $name } could not be played
toast-track-unavailable = { $name } is not available to stream
toast-nothing-available = None of these songs are available to stream
toast-track-outside-off = { $name } was skipped because YouTube Music is turned off in Settings
toast-find-version = Find another version
toast-playback-stopped = Playback stopped after several tracks in a row could not be played
toast-track-timed-out = { $name } timed out. Check your connection
toast-playback-timed-out = Playback stopped after several tracks in a row could not be played. The last one timed out, so check your connection
toast-throttled = { $name } is limiting playback for now. Trying again in a moment
toast-still-throttled = { $name } is still limiting playback. Press play to try again
toast-network-blocked = { $name } is refusing connections from your network. If you use a VPN, try another server or turn it off
toast-library-add-failed = { $name } could not be added to your library
toast-library-remove-failed = { $name } could not be removed from your library
toast-library-added = Added to your library
toast-library-removed-one = Removed { $name } from your library
toast-library-songs-removed = Removed { $count ->
        [one] one song
       *[other] { $count } songs
    } from your library
toast-library-albums-removed = Removed { $count ->
        [one] one album
       *[other] { $count } albums
    } from your library
toast-playlists-removed = Removed { $count ->
        [one] one playlist
       *[other] { $count } playlists
    } from your library
toast-favorite-removed = Removed { $name } from your favorites
toast-favorite-songs-removed = Removed { $count ->
        [one] one song
       *[other] { $count } songs
    } from your favorites
toast-favorite-albums-removed = Removed { $count ->
        [one] one album
       *[other] { $count } albums
    } from your favorites
toast-favorite-artists-removed = Removed { $count ->
        [one] one artist
       *[other] { $count } artists
    } from your favorites
toast-tracks-removed = Removed { $count ->
        [one] one song
       *[other] { $count } songs
    } from { $name }
toast-tracks-removed-unnamed = Removed { $count ->
        [one] one song
       *[other] { $count } songs
    } from the playlist
toast-unpinned = Unpinned { $name }
toast-tags-saved = Saved the tags for { $name }
toast-tags-failed = The tags could not be saved
toast-tags-album-partly-dated = The tags could not be saved, but { $count ->
        [one] one other song
       *[other] { $count } other songs
    } of the album already changed
toast-output-select-failed = Unable to select { $name }
toast-output-default-failed = Unable to select the system default device
toast-output-direct-failed = Unable to play directly on the device
toast-output-rate-failed = Unable to switch the device's sample rate
toast-library-pin-failed = Could not update the pin.
toast-session-needs-provider = Sign in to a streaming service to start a session.
toast-session-join-needs-provider = Sign in to a streaming service to join a session.
toast-session-needs-server = Listen together is unavailable in this build.
toast-session-not-found = No session found for that code.
toast-session-provider = This session plays from { $name }. Sign in to { $name } to join it.
toast-session-full = That session is full.
toast-session-rate-limited = Too many wrong codes. Try again in a few minutes.
toast-session-too-many = Your network has reached its session limit. End one to start another.
toast-session-unreachable = Could not connect to the listening server. Try again later.
toast-session-failed = The session could not be started or joined.
toast-session-lost = Lost the connection to the session
toast-session-ended = Session ended
toast-session-left = You left the session
toast-session-kicked = The host removed you from the session
toast-session-end-failed = Only the host can end the session
toast-session-end-unanswered = The session did not confirm it ended, so you left it
toast-session-queue-full = The session's queue is full
toast-cover-server-saved = Cover server saved
toast-cover-server-empty = Type the address of your cover server first

# trouble
trouble-offline = No connection
trouble-offline-detail = Check your internet connection and try again.
trouble-not-loaded = Could not load
trouble-retry = Try again
trouble-busy = Service is busy
trouble-busy-detail = Too many requests went out at once. Wait a minute and try again.
trouble-blocked = This network is blocked
trouble-blocked-detail = The service is refusing connections from your network. If you use a VPN, try another server or turn it off.
trouble-failed-detail = Something went wrong on the service's side. Try again in a moment.
toast-offline = No connection. Nothing will stream until it is back.
toast-offline-unsupported = { $name } plays downloads only when online.
toast-offline-mode = You are offline. Go online to stream this song.
offline-title = You are offline.
offline-go-online = Go online
toast-download-failed = Could not list the tracks to download.
toast-download-started = Started downloading { $name }
toast-downloads-started = { $count ->
    [one] Started downloading { $count } song
   *[other] Started downloading { $count } songs
}
toast-download-cancelled = Cancelled downloading { $name }
toast-downloads-cancelled = { $count ->
    [one] Cancelled downloading { $count } track
   *[other] Cancelled downloading { $count } tracks
}
toast-settings-broken = Fix line { $name } of settings.toml to save changes
toast-settings-unmoved = Fix { $name } and restart Musicat to keep your settings
toast-tray-unavailable = There is no system tray to put the icon in
toast-autostart-failed = Could not change whether Musicat opens at login
toast-link-copied = Link copied
toast-share-failed = The server could not make a share link
toast-lyrics-copied = Lyrics copied
toast-link-sign-in = Sign in to { $name } to open this link
toast-keybind-taken = { $name } no longer has that shortcut
toast-link-unreadable = That link does not lead anywhere Musicat can open
toast-theme-link-unreadable = That theme link is damaged or holds something other than a theme
toast-theme-install-failed = Cannot install { $name }
toast-theme-delete-failed = Cannot delete { $name }
toast-code-copied = Code copied
toast-settings-save-failed = Settings could not be saved
toast-settings-overwritten = settings.toml changed on disk, so your last change was not saved
toast-library-scanned = { $count ->
    [one] Library scanned, one song found
   *[other] Library scanned, { $count } songs found
}
toast-scan-failed = Your music folders could not be scanned
toast-scan-issues = { $count ->
    [one] One music file or folder could not be read
   *[other] { $count } music files or folders could not be read
}
toast-scan-missing = { $count ->
    [one] One playlist or favorite song points to a missing file
   *[other] { $count } playlist or favorite songs point to missing files
}
toast-folder-removed = Removed { $name }
toast-folder-missing = { $name } is no longer on disk
toast-history-removed = { $count ->
    [one] Removed from history
   *[other] Removed { $count } songs from history
}
toast-history-remove-failed = A song could not be removed from history
toast-history-restore-failed = History could not be restored
toast-history-clear-failed = History could not be cleared

toast-sample-plain = Event has been created
toast-sample-done = Saved to your library
toast-sample-info = Arrive 10 minutes before the event.
toast-sample-warning = Your session ends in five minutes
toast-sample-failed = The server could not be reached
toast-sample-loading = Uploading your tracks
toast-sample-event = Event created
toast-sample-event-detail = Sunday, December 3 at 9:00 AM
toast-sample-delete = Deleted { $name }
toast-sample-undo = Undo
toast-sample-cancel = Cancel
toast-sample-undone = Undone
toast-sample-queued = { $name } added to the queue
toast-sample-long = This toast says a good deal more than the others, so the text has to wrap onto a second and maybe a third line without pushing the close button out of the card
toast-sample-saving = Saving { $name }
toast-sample-saved = Saved { $name }
toast-sample-save-failed = { $name } could not be saved
toast-sample-save-failed-detail = The server answered 503 Service Unavailable
toast-sample-lasting = This one stays until you close it
toast-sample-burst = Toast number { $name }
toast-scrobble-key-refused = { $name } refused your API key
toast-scrobble-key-refused-note = Since 1 December 2026, Last.fm only accepts Last.fm Pro accounts.
toast-queue-saved = Saved { $count ->
    [one] 1 song
   *[other] { $count } songs
} to { $name }
toast-queue-saved-partly = { $name } holds only { $count } of the queue's songs. The others could not be added
toast-queue-saved-none = { $name } was made, but none of the queue's songs could be added
toast-queue-saved-unread = { $name } was made, but whether every song went in could not be checked
toast-queue-saved-once = Songs in the queue more than once were saved once, at their first place

toast-artist-linked = Artist linked to YouTube Music
toast-artist-link-failed = Couldn't link the artist
toast-artist-link-unreadable = That isn't a link to a YouTube Music artist
toast-playback-sync-available = Continue { $name } from another device?
toast-playback-sync-continue = Continue on this device

toast-import-started = Importing { $name }
toast-import-keep-listening = You can keep listening
toast-import-queued = { $name } is waiting for another import to finish
toast-import-not-started = Couldn't start the import
toast-import-done = Playlist imported
toast-import-added = { $count ->
    [one] { $count } song added
   *[other] { $count } songs added
}
toast-import-added-repeats = { $count ->
    [one] { $count } song added
   *[other] { $count } songs added
}{ $repeats ->
    [0] {""}
    [one] { " · " }1 repeat kept once
   *[other] { " · " }{ $repeats } repeats kept once
}
toast-import-some = { $count } of { $total ->
    [one] { $total } song added
   *[other] { $total } songs added
}
toast-import-some-repeats = { $count } of { $total ->
    [one] { $total } song added
   *[other] { $total } songs added
}{ $repeats ->
    [0] {""}
    [one] { " · " }1 repeat kept once
   *[other] { " · " }{ $repeats } repeats kept once
}
toast-import-partial = Playlist partly imported
toast-import-partial-none = Nothing imported from { $name }
toast-import-partial-unavailable-note = { $unavailable ->
    [one] The only song Musicat reached isn't available anymore
   *[other] None of the { $unavailable } songs Musicat reached are available anymore
} · Musicat reached only part of the list
toast-import-partial-note = { $count } of { $total ->
    [one] { $total } song added
   *[other] { $total } songs added
}
toast-import-partial-repeats-note = { $count } of { $total ->
    [one] { $total } song added
   *[other] { $total } songs added
}{ $repeats ->
    [0] {""}
    [one] { " · " }1 repeat kept once
   *[other] { " · " }{ $repeats } repeats kept once
}
toast-import-unreadable-note = { $count } of { $total ->
    [one] { $total } song added
   *[other] { $total } songs added
} · { $unreadable ->
    [one] 1 row couldn't be read
   *[other] { $unreadable } rows couldn't be read
}{ $repeats ->
    [0] {""}
    [one] { " · " }1 repeat kept once
   *[other] { " · " }{ $repeats } repeats kept once
}
toast-import-rows-note = { $count } of { $total ->
    [one] { $total } song added
   *[other] { $total } songs added
}{ $unreadable ->
    [0] {""}
    [one] { " · " }1 row couldn't be read
   *[other] { " · " }{ $unreadable } rows couldn't be read
}{ $local ->
    [0] {""}
    [one] { " · " }1 points to a file on this computer
   *[other] { " · " }{ $local } point to files on this computer
}{ $repeats ->
    [0] {""}
    [one] { " · " }1 repeat kept once
   *[other] { " · " }{ $repeats } repeats kept once
}{ $full ->
    [0] {""}
    [one] { " · " }1 didn't fit
   *[other] { " · " }{ $full } didn't fit
}
toast-import-partial-cut = { $count ->
    [one] 1 song added
   *[other] { $count } songs added
}{ $repeats ->
    [0] {""}
    [one] { " · " }1 repeat kept once
   *[other] { " · " }{ $repeats } repeats kept once
} · Musicat reached only part of the list
toast-import-partial-full-note = { $count } of { $total ->
    [one] { $total } song added
   *[other] { $total } songs added
} · { $full ->
    [one] 1 didn't fit
   *[other] { $full } didn't fit
}{ $repeats ->
    [0] {""}
    [one] { " · " }1 repeat kept once
   *[other] { " · " }{ $repeats } repeats kept once
}
toast-import-partial-full-cut = { $count ->
    [one] 1 song added
   *[other] { $count } songs added
}{ $repeats ->
    [0] {""}
    [one] { " · " }1 repeat kept once
   *[other] { " · " }{ $repeats } repeats kept once
} · Musicat reached only part of the list. { $full ->
    [one] 1 song didn't fit. Make room, then add it under Not added yet
   *[other] { $full } songs didn't fit. Make room, then add them under Not added yet
}
toast-import-updated = Playlist updated
toast-import-updated-added = { $count ->
    [0] No new songs to add
    [one] { $count } new song added
   *[other] { $count } new songs added
}{ $repeats ->
    [0] {""}
    [one] { " · " }1 repeat kept once
   *[other] { " · " }{ $repeats } repeats kept once
}
toast-import-updated-some = { $count } of { $total ->
    [one] { $total } new song added
   *[other] { $total } new songs added
}{ $repeats ->
    [0] {""}
    [one] { " · " }1 repeat kept once
   *[other] { " · " }{ $repeats } repeats kept once
}
toast-import-up-to-date = The playlist is already up to date
toast-import-up-to-date-repeats = { $repeats ->
    [one] 1 repeat kept once
   *[other] { $repeats } repeats kept once
}
toast-import-stopped = Import stopped
toast-import-stopped-note = { $count ->
    [one] The song already added stays in the playlist
   *[other] The { $count } songs already added stay in the playlist
}
toast-import-failed = Couldn't import { $name }
toast-import-failed-unavailable = The list is private or no longer exists
toast-import-failed-changed = The service kept answering in a way Musicat can't read. Try again later
toast-import-failed-empty = There were no songs Musicat could bring over
toast-import-failed-gone = The playlist was deleted while it was being filled
toast-import-failed-refused = Your account wouldn't take the playlist
toast-import-failed-busy = The service kept asking Musicat to wait. Try again later
toast-import-full = { $name } is full
toast-import-full-note = { $count ->
    [one] 1 song didn't fit. Make room, then add it under Not added yet
   *[other] { $count } songs didn't fit. Make room, then add them under Not added yet
}
toast-open-playlist = Open playlist
toast-import-review = { $review ->
    [one] Review 1 song
   *[other] Review { $review } songs
}
toast-import-review-added = Added { $name }
toast-import-review-refused = The playlist wouldn't take { $name }
toast-import-review-full = The playlist is full, so { $name } didn't fit
toast-import-review-failed = Couldn't add { $name }. Try again in a moment
toast-import-review-skipped = Skipped { $name }
toast-import-review-skip-failed = Couldn't skip { $name }
toast-import-review-unskip-failed = Couldn't bring back { $name }
toast-import-review-search-failed = Couldn't search right now. Try again in a moment
toast-import-continue-failed = Couldn't continue the import. Try again in a moment
