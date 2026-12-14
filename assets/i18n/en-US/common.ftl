# common
common-left = Left
common-right = Right
common-search = Search
common-unknown = Unknown
common-not-provided = Not provided
common-not-available = Not available
common-unavailable = { $name } (unavailable)
common-cancel = Cancel
common-save = Save
common-delete = Delete
common-play = Play
common-more = More
common-previous = Previous
common-next = Next
common-dismiss = Dismiss
common-clear = Clear
common-undo = Undo
common-redo = Redo
common-cut = Cut
common-copy = Copy
common-paste = Paste
common-show-all = Show all
common-show-less = Show less
common-open-named = Open { $name }
shelf-earlier = Earlier
common-local-files = Local files
common-server-address = Server address
common-api-key = API key
common-not-now = Not now
common-not-connected = Not connected
common-sonora = Sonora
common-musicat = Musicat
common-more-count = +{ $count }
option-variants = Variants of { $name }
table-sorted-ascending = Sorted ascending
table-sorted-descending = Sorted descending
range-from = From
range-to = To
rail-back = Scroll back
rail-forward = Scroll forward
number-group = { "," }

# units
unit-percent = { $value }%
unit-db = { $value } dB
unit-hz = { $value } Hz
unit-khz = { $value } kHz
unit-bpm = { $value } BPM
unit-kbps = { $value } kbps
unit-gb = { $value } GB
unit-mb = { $value } MB
unit-px = { $value } px
runtime-seconds = { $seconds }s
runtime-minutes = { $minutes }m { $seconds }s
runtime-hours = { $hours }h { $minutes }m

# navigation
nav-history = Recents
nav-releases = New Releases
nav-home = Home
nav-new = Editors' Picks
nav-search = Search
nav-library = Your Library
sidebar-library = Library
nav-settings = Settings
account-profile = Profile
account-log-out = Log Out

# the profile dialog the account button opens
profile-close = Close profile
profile-handle = @{ $handle }
profile-presence-online = Online
profile-presence-listening = Online · Listening now
profile-share = Share
profile-share-unavailable = Profiles have no public link yet, so there is nothing to share
profile-edit = Edit profile
profile-friends = { $count ->
    [one] { $count } friend
   *[other] { $count } friends
}
profile-card-menu = Card options
profile-card-menu-named = { $card } options
profile-card-ranged = { $card } · { $range }
profile-range-week = Last 7 days
profile-range-month = Last 30 days
profile-range-all = All time
profile-now-playing = Now playing
profile-nothing-playing = Nothing is playing
profile-top-tracks = Top tracks
profile-top-artists = Top artists
profile-top-none = No plays in this range yet
profile-top-source = From plays on this computer
profile-plays = { $count ->
    [one] { $count } play
   *[other] { $count } plays
}
profile-track-plays = { $artists } · { $count ->
    [one] { $count } play
   *[other] { $count } plays
}
profile-recent = Recently played
profile-recent-none = Songs you play show up here
profile-recent-failed = Your listening history could not be loaded
profile-library-failed = Your library could not be loaded
profile-pinned-playlists = Pinned playlists
profile-playlists-none = You have no playlists yet
profile-playlists-unpinned = No playlists pinned. Choose some from this card's menu
profile-choose-playlists = Pick up to { $max } playlists to pin
profile-choose-done = Done
profile-playlist-tracks = { $count ->
    [one] { $count } song
   *[other] { $count } songs
}
profile-saved-albums = Saved albums
profile-albums-none = You have no saved albums yet
profile-albums-total = { $count ->
    [one] { $count } album in your library
   *[other] { $count } albums in your library
}
profile-menu-choose-playlists = Choose playlists
profile-menu-move-up = Move up
profile-menu-move-down = Move down
profile-menu-move-across = Move to the other column
profile-menu-hide = Hide card
profile-menu-show = Show
profile-visibility-everyone = Visible to everyone
profile-visibility-friends = Visible to friends only
profile-visibility-friends-short = Friends
profile-visibility-note = A preview kept on this computer: profiles are not shared with anyone yet
profile-hidden = Hidden
profile-card-slot = { $card }. Drag to move it, or use its menu
profile-drop-end = { $section ->
        [hidden] End of hidden column { $column }
       *[shown] End of shown column { $column }
    }. Drop a card here, or use a card's menu
profile-hidden-caption = Only you see these
profile-hidden-empty = Drag a card here to hide it from your profile
profile-shown-empty-title = No cards shown yet
profile-shown-empty = Drag a card here to show it on your profile
profile-edit-title = Edit profile
profile-edit-picture = Choose picture
profile-edit-picture-remove = Remove picture
profile-edit-name = Display name
profile-edit-name-placeholder = Your name
profile-edit-name-empty = Enter a name
profile-edit-name-long = Keep the name to { $max } characters
profile-edit-handle = Handle
profile-edit-handle-placeholder = handle
profile-edit-handle-invalid = Use 3 to 30 lowercase letters, numbers or underscores
profile-edit-bio = Bio
profile-edit-bio-placeholder = A line about what you listen to
profile-edit-bio-long = Keep the bio to { $max } characters
profile-edit-counts = Name { $name }/{ $name_max } · Bio { $bio }/{ $bio_max }
profile-edit-local-note = Musicat cannot save a profile to your account yet. Save keeps these changes on this computer until Musicat quits, and no one else sees them.
profile-edit-save = Save
profile-demo-badge = Demo
profile-demo-bio = Late-night synth records, field recordings and anything with a brass section. Ask me about the tape I found in a Gothenburg flea market.
profile-demo-open = Friends demo
profile-demo-title = Demo profile with made-up data
profile-demo-detail = Musicat has no friends, requests or shared profiles yet. This shows how they could look on someone else's profile. Nothing here is sent, saved or seen by anyone.
profile-demo-back = Back to your profile
profile-demo-state = Demo request state
profile-demo-state-none = Not friends
profile-demo-state-sent = You sent a request
profile-demo-state-received = They sent you a request
profile-demo-state-friends = Friends
profile-demo-friends-only = Only { $name }'s friends see this
profile-friend-add = Add friend
profile-friend-sent = Request sent
profile-friend-cancel = Cancel request
profile-friend-accept = Accept
profile-friend-decline = Decline request
profile-friend-status = Friends
profile-friend-remove = Remove friend
account-label-numbered = { $label } ({ $number })
nav-songs = Songs
nav-albums = Albums
nav-playlists = Playlists
nav-artists = Artists
nav-local = Local Music
nav-back = Back
nav-forward = Forward
nav-trail = Navigation history
nav-sidebar = Toggle sidebar
nav-sidebar-right = Show or hide lyrics and queue
nav-pinned = Pinned
nav-unpin = Unpin
nav-pin-hint = Drop here to pin

# customizing the bars
panels-customize = Customize panels
panels-title = Customize panels
panels-offers = Items to add
panels-remove = Remove { $name }
panels-restore = Reset
panels-done = Done
panels-separator = Separator
toolbar-menu = Toolbar
toolbar-sidebar = Sidebar
toolbar-sidebar-right = Lyrics and queue
panels-slot-title-start = Title bar, start
panels-slot-title-end = Title bar, end
panels-slot-sidebar = Sidebar
panels-slot-library = Sidebar library
panels-slot-player = Player bar
library-liked-songs = Favorites
library-no-songs = No favorites yet
library-no-albums = No saved albums yet
library-no-playlists = No playlists yet
library-no-artists = No favorite artists yet
library-no-local-songs = No imported songs found
library-no-local-albums = No imported albums found
library-no-local-artists = No imported artists found
library-no-local-playlists = No local playlists yet
library-no-catalog-songs = No songs found
library-no-catalog-albums = No albums found
library-no-catalog-artists = No artists found
library-no-matches = No matches
library-not-loaded = Your library did not load
library-scanning = Looking through your folders…
library-scanning-progress = Reading your music… { $read } of { $found }
library-part-not-loaded = This part of your library did not load
library-local-unconfigured = Configure your local library

# app menu
app-refresh = Refresh
app-dev-badge = dev
app-dev-build = Development build
app-dev-build-branch = Development build of { $branch }
downloads-active = Downloading
downloads-left = { $count ->
    [one] { $count } song left
   *[other] { $count } songs left
}
downloads-eta = About { $minutes } min left
downloads-paused = Paused by the service, resuming in { $seconds } s
downloads-cancel = Cancel download
downloads-cancel-all = Cancel all downloads
app-sign-out = Sign Out
app-quit = Quit
app-settings = Settings…
app-hide = Hide Musicat
app-hide-others = Hide Others
app-show-all = Show All
app-edit = Edit
app-select-all = Select All
app-window = Window
app-close-window = Close Window
app-minimize = Minimize
app-zoom = Zoom
window-maximize = Maximize
window-restore = Restore

# tray menu
tray-show = Show Musicat
tray-play = Play
tray-pause = Pause

# table columns
column-played-at = Played
column-index = #
column-title = Title
column-artist = Artist
column-album = Album
column-genre = Genre
column-date-added = Date added
column-date-liked = Date liked
column-random = Random
column-added-by = Added by
column-modified = Modified
column-length = Length
column-plays = Plays
column-name = Name
column-owner = Owner
column-year = Year
column-tracks = Tracks

# filters
filter-history = Filter listening history
history-empty = Tracks you play will appear here.
history-not-loaded = Listening history could not be loaded.
history-clear = Clear history
history-clear-title = Clear listening history
history-clear-confirm = Every play is removed from this device. This cannot be undone.
filter-library = Filter your library
filter-album = Filter album tracks
filter-reset = Reset filters
filter-duration = Duration
filter-year = Year
filter-tracks = Tracks
filter-hide-explicit = Hide explicit
filter-favorites = Favorites only
filter-downloaded = Downloaded
filter-owned = By you
filter-local-only = Local only
filter-streaming-only = Streaming only

# view
view-list = List
view-cards = Grid

# toolbar
tool-sort = Sort
tool-filters = Filters
tool-account = Account

# release kinds
release-album = Album
release-single = Single
release-compilation = Compilation
release-ep = EP
release-audiobook = Audiobook
release-podcast = Podcast
kind-song = Song
kind-artist = Artist
kind-album = Album
kind-playlist = Playlist
kind-folder = Folder
kind-station = Radio station

# song languages
language-ar = Arabic
language-de = German
language-en = English
language-es = Spanish
language-fr = French
language-hi = Hindi
language-it = Italian
language-ja = Japanese
language-ko = Korean
language-pt = Portuguese
language-ru = Russian
language-tr = Turkish
language-uk = Ukrainian
language-zh = Chinese
language-zxx = No linguistic content

# counts
count-songs =
    { $count ->
        [one] { $count } song
       *[other] { $count } songs
    }
count-releases =
    { $count ->
        [one] { $count } release
       *[other] { $count } releases
    }
count-tracks =
    { $count ->
        [one] { $count } track
       *[other] { $count } tracks
    }
count-playlists =
    { $count ->
        [one] { $count } playlist
       *[other] { $count } playlists
    }
count-folders =
    { $count ->
        [one] { $count } folder
       *[other] { $count } folders
    }

# dates
date-just-now = Just now
date-minute-ago = A minute ago
date-minutes-ago = { $count } minutes ago
date-today = Today at { $time }
date-yesterday = Yesterday at { $time }
date-time = { $date }, { $time }
date-month-year = { $month } { $year }
date-full = { $month } { $day }, { $year }
month-1 = Jan
month-2 = Feb
month-3 = Mar
month-4 = Apr
month-5 = May
month-6 = Jun
month-7 = Jul
month-8 = Aug
month-9 = Sep
month-10 = Oct
month-11 = Nov
month-12 = Dec

nav-pin = Pin
nav-nothing-pinned = Nothing here
nav-pins-alphabetical = Alphabetical
nav-pins-kind = By type
nav-show-full-library = Show full library
nav-return-top = Back to top

# power
wake-reason = Music is playing
autostart-reason = Open Musicat when you log in
