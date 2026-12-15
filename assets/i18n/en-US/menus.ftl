# track menu
menu-new-playlist = New playlist
menu-new-folder = New folder
menu-import-playlist = Import playlist…
menu-playlist-from-folder = Playlist from folder…
menu-no-playlists = No playlists
menu-search-playlists = Search a playlist
menu-search-folders = Search a folder
menu-save-library = Library
menu-add-to-library = Add to Favorites
menu-remove-from-library = Remove from Favorites
menu-remove-tracks-from-playlist = { $count ->
    [one] Remove { $count } track from playlist
   *[other] Remove { $count } tracks from playlist
}
menu-remove-tracks-from-history = { $count ->
    [one] Remove { $count } track from history
   *[other] Remove { $count } tracks from history
}
menu-download = Download
menu-remove-download = Remove download
menu-downloading = Downloading. Click to stop
menu-start-radio = Start radio
menu-go-to-album = Go to album
menu-go-to-artist = Go to artist
menu-go-to-playlist = Go to playlist
menu-go-to-folder = Go to folder
menu-move-to-folder = Move to folder
menu-folder-top = No folder
menu-view-details = View details
menu-copy-link = Copy link
menu-select-all = Select all
menu-remove-from-queue = Remove from queue
menu-export-playlist = Export playlist…
menu-add-playlist-to-library = Add to Library
menu-remove-playlist-from-library = Remove from Library
menu-make-playlist-public = Make public
menu-make-playlist-private = Make private
menu-play-artist = Play artist
menu-play-album = Play album
menu-play-playlist = Play playlist

# playlist editor
menu-copy-link-none = This has no link to share
menu-copy-link-local = Local artists and playlists have no link
menu-play-next = { $count ->
    [1] Play next
    [one] Play { $count } track next
   *[other] Play { $count } tracks next
}
menu-add-to-queue = { $count ->
    [1] Add to queue
    [one] Add { $count } track to queue
   *[other] Add { $count } tracks to queue
}
menu-play-last = { $count ->
    [1] Play last
    [one] Play { $count } track last
   *[other] Play { $count } tracks last
}
menu-delete-track-files = { $count ->
    [1] Delete track file
    [one] Delete { $count } track file
   *[other] Delete { $count } track files
}
menu-add-to-playlist = { $count ->
    [1] Add to playlist
    [one] Add { $count } track to playlist
   *[other] Add { $count } tracks to playlist
}

# smart rules
smart-rules-create-title = New smart playlist
smart-rules-edit-title = Smart rules
smart-rules-loading = Reading the rules from the server…
smart-rules-saving = Saving…
smart-rules-failed-title = The rules could not be read
smart-rules-match-all = Match all
smart-rules-match-any = Match any
smart-rules-match-toggle = Match all of these rules, or any of them
smart-rules-of-following = of the following
smart-rules-add-condition = Add condition
smart-rules-add-group = Add group
smart-rules-remove-group = Remove this group
smart-rules-remove-condition = Remove this rule
smart-rules-empty-group = No rules here yet
smart-rules-field = Field
smart-rules-custom-field = Custom field
smart-rules-custom-field-pick = Custom field…
smart-rules-custom-field-placeholder = Tag name
smart-rules-operator = Operator
smart-rules-value-placeholder = Value
smart-rules-range-and = and
smart-rules-true = Yes
smart-rules-false = No
smart-rules-unknown-note = Kept as the server sent it
smart-rules-synced-title = This playlist syncs from a file
smart-rules-synced-message = The next scan can overwrite an edit made here.
smart-rules-sort-label = Sort by
smart-rules-sort-placeholder = title, dateloved, random…
smart-rules-order-none = No direction
smart-rules-order-asc = Ascending
smart-rules-order-desc = Descending
smart-rules-order-toggle = Sort direction
smart-rules-limit-label = Limit
smart-rules-limit-placeholder = All matches
smart-rules-problem-empty-group = The group holds no rules
smart-rules-problem-missing-field = The condition names no field
smart-rules-problem-range = A range takes a lower and an upper bound
smart-rules-problem-days = A day count takes a number
smart-rules-problem-playlist = A playlist rule takes a playlist
smart-rules-problem-truth = The rule takes a truth value
smart-rules-problem-compared = The value does not fit the rule
smart-rules-problem-boolean = A boolean field takes a truth value
smart-rules-problem-bad-order = The order is asc or desc

# playlist editor
playlist-name-label = Name
playlist-name-placeholder = Playlist name
playlist-name-empty = Enter a name
playlist-name-too-long = Keep the name to { $max } characters
playlist-description-label = Description
playlist-description-placeholder = Add an optional description
playlist-description-too-long = Keep the description to { $max } characters
playlist-description-count = { $count }/{ $max }
playlist-create-title = Create playlist
playlist-queue-repeats = { $count ->
    [one] A song is in the queue twice. Playlists here hold each song once, so its later place will be left out.
   *[other] Some songs are in the queue more than once. Playlists here hold each song once, so { $count } later places will be left out.
}
playlist-queue-outside = { $count ->
    [one] A song from another service can't go in this account's playlists, so the playlist won't hold it.
   *[other] { $count } songs from other services can't go in this account's playlists, so the playlist won't hold them.
}
playlist-create-shelf = Save to
playlist-edit-title = Edit playlist
playlist-cover-choose = Choose picture
playlist-cover-remove = Remove cover
playlist-cover-unopenable = Musicat can't open this file
playlist-cover-too-large = This picture is larger than 40 MB
playlist-cover-not-a-picture = This file is not a JPEG, PNG or WebP picture

# cover viewer
playlist-delete-title = Delete playlist
folder-name-placeholder = Folder name
folder-create-title = Create folder
folder-rename-title = Rename folder
folder-delete-title = Delete folder
folder-delete-confirm = Delete “{ $name }”? The playlists in it stay in your library.
playlist-again-title = Add it again?
playlist-again-confirm = This track is already in “{ $name }”. Add another copy?
playlist-again-add = Add again

# station editor

# confirm

# cover viewer
cover-view = View cover
cover-zoom-in = Zoom in
cover-zoom-out = Zoom out
cover-zoom-fit = Fit to window
cover-copy-address = Copy image address

# confirm
confirm-delete-track-files-title = Delete track files?
confirm-delete-track-files = { $count ->
    [one] The file will be permanently deleted from disk. This cannot be undone.
   *[other] The { $count } files will be permanently deleted from disk. This cannot be undone.
    }
confirm-remove-downloads-title = Remove all downloads?
confirm-remove-downloads = Every song you downloaded is deleted from this computer, from every service. They stream again until you download them once more.
confirm-remove-account-downloads = Every song you downloaded on this Musicat account is deleted from this computer. They stream again until you download them once more.
confirm-sign-out-title = Log out of Musicat?
confirm-sign-out = This signs out on this computer only and deletes this Musicat account's downloads, cached audio and saved pages from this computer. Your playlists, library, settings and other services stay intact.
confirm-delete-named = Delete “{ $name }”? This cannot be undone.
confirm-open-website-title = Open a website?
confirm-open-website = This opens { $url } in your browser.
confirm-continue = Continue

# playlist import
playlist-import-label = Or import from a link or a file
playlist-import-link-name = Playlist link
playlist-import-clear-file = Remove file
playlist-import-choose = Choose file
playlist-import-choose-prompt = Choose a playlist file
playlist-import-filter-supported = Playlist files
playlist-import-filter-lists = CSV, TSV and text files
playlist-import-filter-m3u = M3U playlists
playlist-import-filter-all = All files
playlist-import-local-prompt = Choose an M3U playlist
playlist-import-placeholder = Paste a playlist link
playlist-import-sign-in = Sign in to import playlists
playlist-import-offline = You're offline
playlist-import-reading = Reading the list…
# the group around a found list's card, which a screen reader names apart from what the card says
playlist-import-preview-name = Playlist preview
# a problem as a screen reader hears it, the problem first and then what to do about it
playlist-import-problem-said = { $title }. { $hint }
playlist-import-start = Import
playlist-import-update = Update playlist
playlist-import-new = Import as new
playlist-import-open = Open playlist
playlist-import-card = { $list ->
    [album] { $service } album · { $count ->
        [one] { $count } song
       *[other] { $count } songs
    }
    [track] { $service } song
    [likes] Liked on { $service } · { $count ->
        [one] { $count } song
       *[other] { $count } songs
    }
   *[playlist] { $service } playlist · { $count ->
        [one] { $count } song
       *[other] { $count } songs
    }
}
playlist-import-card-uncounted = { $list ->
    [album] { $service } album
    [track] { $service } song
    [likes] Liked on { $service }
   *[playlist] { $service } playlist
}
playlist-import-card-owner = { $line } · { $owner }
playlist-import-parts = Playlists here hold up to 5,000 songs, so this one goes into { $count } playlists
playlist-import-running = This list is being imported right now. Open its playlist to follow along, or import it again as a new playlist.
playlist-import-running-named = This list is being imported into { $name } right now. Open it to follow along, or import it again as a new playlist.
playlist-import-running-arriving = This list is being imported into { $name } right now. Its playlist opens here once the first songs are in.
playlist-import-earlier = You imported this before (last import: { $when }). Updating adds new songs and keeps your edits.
playlist-import-earlier-named = You imported this into { $name } before (last import: { $when }). Updating adds new songs and keeps your edits.
playlist-import-earlier-counted =
    { $count ->
        [one] You imported this into { $name } (1 song) before (last import: { $when }). Updating adds new songs and keeps your edits.
       *[other] You imported this into { $name } ({ $count } songs) before (last import: { $when }). Updating adds new songs and keeps your edits.
    }
playlist-import-unrecognised = Musicat can't import this link
playlist-import-unrecognised-hint = Paste a link to a playlist, album or song on YouTube Music, YouTube, SoundCloud, Spotify, Apple Music or Deezer.
playlist-import-mix = Mixes can't be imported
playlist-import-mix-hint = YouTube mixes change each time they open. Save it as a playlist first, then paste that link.
playlist-import-elsewhere = { $service } doesn't share its playlists with other apps
playlist-import-elsewhere-hint = Export the playlist from { $service } as a CSV file, and import that file instead.
playlist-import-unavailable = This playlist is private or doesn't exist
playlist-import-unavailable-hint = Make it public, check the link, or export it as a CSV or M3U file instead.
playlist-import-dead = This link leads nowhere
playlist-import-dead-hint = Check the link and paste it again.
playlist-import-changed = Musicat couldn't read this page
playlist-import-changed-hint = Try again later, or export the playlist as a file.
playlist-import-busy = The service is turning requests away for now
playlist-import-busy-hint = Wait a few minutes, then paste the link again.
playlist-import-lookup-note = To find better matches, song titles, artists and the codes that identify recordings may be looked up on Deezer and MusicBrainz.
playlist-import-empty = This playlist has no songs
playlist-import-empty-hint = Paste a link to a list with songs in it.
playlist-import-offline-hint = Connect to the internet to import a playlist.
playlist-import-file-card = { $format ->
    [exportify] Exportify file
    [soundiiz] Soundiiz file
    [tunemymusic] TuneMyMusic file
    [takeout] Google Takeout file
    [apple] Apple Music file
    [m3u] M3U file
   *[sheet] Playlist file
} · { $count ->
    [one] { $count } song
   *[other] { $count } songs
}
playlist-import-file-name = From { $file }
playlist-import-unreadable = { $count ->
    [one] 1 row in this file couldn't be read, so it will be left out.
   *[other] { $count } rows in this file couldn't be read, so they will be left out.
}
playlist-import-local = { $count ->
    [one] 1 song points to a file on this computer, so it will be left out.
   *[other] { $count } songs point to files on this computer, so they will be left out.
}
playlist-import-repeats = { $count ->
    [one] 1 song is listed more than once. It will be added once.
   *[other] { $count } songs are listed more than once. Each will be added once.
}
playlist-import-file-kind = Musicat can't read this kind of file
playlist-import-file-kind-hint = Choose a CSV, M3U or text playlist file.
playlist-import-file-large = This file is too large
playlist-import-file-large-hint = Files up to 20 MB can be imported. Split the playlist into smaller files and import each one.
playlist-import-file-unreadable = Musicat couldn't open this file
playlist-import-file-unreadable-hint = Check that the file is still there, then choose it again.
playlist-import-no-titles = This file has no song titles Musicat can read
playlist-import-no-titles-hint = Export the playlist again with its song titles and artists, then choose that file.
playlist-import-local-only = This playlist only lists files on your computer
playlist-import-local-only-hint = Switch to your local library and use Import playlist there instead.
import-service = { $service ->
    [youtube-music] YouTube Music
    [youtube] YouTube
    [soundcloud] SoundCloud
    [spotify] Spotify
    [apple-music] Apple Music
    [deezer] Deezer
    [tidal] Tidal
    [csv] CSV
   *[m3u] M3U
}
