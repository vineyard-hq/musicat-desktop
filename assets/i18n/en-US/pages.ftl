members-title = Members
members-empty = Start or join a session to see who is listening with you
members-picked = Queued the song playing now

# welcome (Musicat)
welcome-title = Sign in to Musicat
welcome-scroll = Sign-in form
welcome-browser = Continue in browser
welcome-browser-waiting = Waiting for your browser…
welcome-browser-note = Finish signing in in the browser window that opened, then come back here.
welcome-browser-retry = Try again
welcome-browser-declined = Sign-in was cancelled in the browser.
welcome-browser-refused = The Musicat sign-in service turned the sign-in down. Try again.
welcome-browser-unreachable = Can't reach Musicat right now. Check your connection and try again.
welcome-browser-rejected = Musicat didn't accept the sign-in. Try again.
welcome-browser-failed = Couldn't sign in through the browser. Try again.

# login
login-restoring = Checking your saved session…
login-authorizing = Waiting for authorization in your browser…
login-browser-confirmed = Return to Musicat to finish signing in.
login-browser-unfinished = Sign-in didn't finish. You can return to Musicat.
login-signed-in = Signed in as { $name }
login-failed-title = Sign-in failed
login-window-title = Sign in to { $provider }
login-problem-region = The service is unavailable in your region.
login-problem-credentials = Your saved session for this service is no longer valid. Sign in again to continue.
login-problem-password = The server did not accept that username and password. Check them and try again.
login-problem-network = Musicat could not reach the music service. Check your internet connection and try again.
login-problem-blocked = The music service is refusing connections from your network. If you use a VPN, try another server or turn it off.
login-problem-cancelled = The sign-in was not approved in the browser, or ran out of time. Start again to finish.
login-problem-refused = The service turned down the sign-in. Wait a moment and try again.
login-problem-cookies = Those cookies are not signed in to an account. Sign in first, then copy the whole Cookie header.
login-problem-premium = This service requires a paid account for playback.
login-problem-subscription = The subscription is unavailable.
login-sign-in = Sign in with { $provider }
login-connect-cookies = Paste cookies manually
login-cookie-open = Open { $provider }
login-cookie-submit = Continue
login-cookie-hint = Paste the Cookie request header here
login-cookie-step-1 = Open music.youtube.com and make sure you are signed in. An incognito window works best.
login-cookie-step-2 = Press F12, open the Network tab and reload the page.
login-cookie-step-3 = Select any request named "browse" or "next".
login-cookie-step-4 = In Headers, find Cookie under Request Headers, right-click it and copy its value.
login-cookie-step-note = Make sure to paste the whole value, including SAPISID and __Secure-3PAPISID.
login-cookie-header-title = Paste your { $provider } cookies to finish signing in
login-guest-title = Guest mode
login-guest-use = Use Guest mode
login-device-code = Enter this code at { $url }
login-quick-connect = Sign in with Quick Connect
login-username-hint = Username
login-password-hint = Password
login-account-title = Choose an account
login-account-detail = This session is signed in to more than one Google account. Pick the one Musicat should use.
login-profile-title = Choose a profile
login-profile-detail = This account has more than one profile. Pick the one Musicat should use.
login-server-pick-title = Choose a server
login-server-pick-detail = Choose a server for this account.
login-library-title = Choose a music library
login-library-detail = This server has more than one music library. Pick the one Musicat should show.
login-choose-title = Sign in to { $provider }
login-choose-detail = Choose how to sign in to { $provider }.
login-providers = Music services
login-welcome-title = Welcome to Musicat
login-welcome-detail = You can add more services later in Settings.
login-or = or
login-offline-title = Offline
login-offline-use = Continue offline

# album and playlist pages

# playlist folder page
folder-empty = This folder is empty
folder-missing = This folder is no longer in your library

# artist page
artist-eyebrow = Artist
artist-monthly-listeners = { $count ->
    [one] { $value } monthly listener
   *[other] { $value } monthly listeners
}
artist-followers = { $count ->
    [one] { $value } follower
   *[other] { $value } followers
}
artist-popular = Popular
artist-popular-empty = Nothing to play from this artist yet
artist-favorite-songs = Your favorite songs
artist-favorite-songs-count = { $count ->
    [one] { $count } song in your Favorites
   *[other] { $count } songs in your Favorites
}
artist-releases = Releases
release-countdown-heading = Release countdown
release-countdown-left =
    Out in { $days ->
        [one] { $days } day
       *[other] { $days } days
    }, { $hours ->
        [one] { $hours } hour
       *[other] { $hours } hours
    }, { $minutes ->
        [one] { $minutes } minute
       *[other] { $minutes } minutes
    } and { $seconds ->
        [one] { $seconds } second
       *[other] { $seconds } seconds
    }
release-countdown-days = { $count ->
        [one] Day
       *[other] Days
    }
release-countdown-hours = { $count ->
        [one] Hour
       *[other] Hours
    }
release-countdown-minutes = { $count ->
        [one] Minute
       *[other] Minutes
    }
release-countdown-seconds = { $count ->
        [one] Second
       *[other] Seconds
    }
artist-filter-all = All
artist-filter-singles = Singles
artist-filter-eps = EPs
artist-appears-on = Appears on
artist-playlists = Playlists
album-also-like = You might also like
album-more-by = More by { $artist }
album-similar-artists = Similar artists
album-label = ℗ { $label }
album-disc = Disc { $number }
album-disc-work = Disc { $number } · { $work }
album-other-tracks = Other tracks

# user profile page
user-eyebrow = Profile
user-followers = { $count ->
    [one] { $value } follower
   *[other] { $value } followers
}
user-following = { $count ->
   *[other] { $value } following
}
user-playlists = Public playlists
user-playlists-empty = No public playlists yet

# home page
home-quick-picks = Quick picks
home-quick-picks-empty = Like a few songs and they will show up here
home-recently-added = Recently added
home-newest-releases = Newest releases
home-recently-played = Recently played
home-most-played = Most played
home-favorite-albums = Favorite albums
home-artists = Artists
home-collection-albums = Albums from your collection
home-from-library = From the library

# powerbar (quick search)
powerbar-title = Quick search
powerbar-label = Search
powerbar-shortcut = Search ({ $shortcut })
powerbar-all = See all results for “{ $query }”
powerbar-open = Open
powerbar-queue = Queue
powerbar-song = Go to song

# search page
search-placeholder = What do you want to listen to?
search-browse = Browse
search-back-to-browse = Back to Browse
search-press-enter = Press Enter to see every match
search-submit = Search
search-youtube-paused = YouTube Music search paused
search-youtube-paused-detail = YouTube Music refused the search. Try again in a minute. You can still search your library.
search-filter-all = All
search-filters = Search filters
search-open-link = Open link in Musicat
search-recent = Recent searches
search-forget = Remove from history
search-clear = Clear all
search-clear-recent = Clear recent searches
genre-empty = Nothing to show here yet
genre-featured = Featured
search-best-match = Best match
search-outside = On { $source }
search-outside-waiting = Searching…
search-outside-failed = { $source } didn't answer
search-outside-plays = Plays from { $source } without signing in
version-live = Live
version-session = Session
version-acoustic = Acoustic
version-edit = Edit
version-alternate = Alternate
version-clean = Clean
version-remaster = Remaster
version-remix = Remix
version-demo = Demo
version-instrumental = Instrumental
version-video = Video
version-album = Album version
version-rerecorded = Re-recorded
search-no-matches = No matches
search-no-primary-matches = No matches in your current source
search-results = Results
search-artists = Artists
search-albums-playlists = Albums & playlists
search-tag = { $kind } ·
search-saved =
    { $count ->
        [one] { $count } song in Library
       *[other] { $count } songs in Library
    }

# song page
song-eyebrow = Song
song-view-album = View album
song-on-album = On { $album }
song-similar = More like this
song-yours = Yours
song-yours-plays = { $count ->
    [one] Played once
   *[other] Played { $count } times
}
song-yours-liked = Liked on { $date }
song-yours-liked-undated = Liked
song-yours-playlists = { $count ->
    [one] In your playlist
   *[other] In your playlists
}
song-show-in-folder = Show in folder
song-album-artist = Album artist
song-streams-count = { $count ->
    [one] { $shown } stream
   *[other] { $shown } streams
}
song-position = Position
song-label = Label
song-disc-track = Disc { $disc }, track { $track }
song-track = Track { $track }
song-credits = Credits
song-description = Description
song-waveform = Song waveform
song-comments-title = { $count ->
    [one] { $shown } comment
   *[other] { $shown } comments
}
song-fans = Top fans
song-fans-boards = Fan rankings
song-fans-top = All time
song-fans-first = First days
song-fans-top-caption = Most plays of all time
song-fans-first-caption = { $days ->
    [one] Most plays on its first day out
   *[other] Most plays in its first { $days } days out
}
song-fan-plays = { $count ->
    [one] { $shown } play
   *[other] { $shown } plays
}
song-performed-by = Performed by
song-credits-performance = Performers
song-credits-writing = Composition & lyrics
song-credits-production = Production & engineering
song-credits-sources = Sources
song-role-main-artist = Main artist
song-role-featured-artist = Featured artist
song-role-performer = Performer
song-role-remixer = Remixer
song-role-actor = Actor
song-role-conductor = Conductor
song-role-orchestra = Orchestra
song-role-composer = Composer
song-role-lyricist = Lyricist
song-role-writer = Writer
song-role-arranger = Arranger
song-role-producer = Producer
song-role-co-producer = Co-producer
song-role-mixing-engineer = Mixing engineer
song-role-mastering-engineer = Mastering engineer
song-role-recording-engineer = Recording engineer
song-role-engineer = Engineer
song-role-publisher = Publisher
song-role-assistant-engineer = Assistant engineer
song-role-executive-producer = Executive producer
song-role-vocalist = Vocals
song-role-background-vocalist = Background vocals
song-role-programmer = Programming
song-role-soloist = Soloist
song-role-choir = Choir
song-role-chorus-master = Chorus master
song-role-concertmaster = Concertmaster
song-tempo = Tempo
song-language = Language
song-explicit = Explicit
song-local = Local file
library-linked = From your YouTube library
detail-linked-signed-out = YouTube signed this computer out. Sign in again to open this playlist
detail-linked-reconnect = Sign in again
detail-linked-incomplete = Some of this playlist could not be read. Refresh to try again
detail-linked-left-out = { $count ->
    [one] { $count } item is only on YouTube
   *[other] { $count } items are only on YouTube
}
artist-about = About the artist
artist-about-fallback = Explore the artist's popular songs and releases.
artist-about-open = Go to artist
artist-about-looking = Looking this artist up…
artist-about-failed = Couldn't load this artist's profile.
artist-about-retry = Retry
artist-about-unlinked = No YouTube Music profile is linked to this artist.
artist-link-open = Link YouTube Music artist…
artist-link-title = Link a YouTube Music artist
artist-link-detail = Paste the link of this artist's page on YouTube Music. Their biography, picture and songs there then show on this page for everyone in your library.
artist-link-hint = https://music.youtube.com/channel/…
artist-link-save = Link
artist-about-tentative = Matched as a best guess, so these details may be about another artist with the same name.
artist-about-credit = From { $source }
artist-about-credit-license = From { $source } · { $license }
artist-about-credit-author = From { $source } · { $author }
artist-about-credit-author-license = From { $source } · { $author } · { $license }
artist-about-portrait-credit = Photo: { $author } · { $license } · { $source }
artist-about-credits = Credits
artist-about-credit-page = Source
artist-about-credit-license-link = License
artist-about-links = Elsewhere
artist-link-official = Official site
artist-link-bandcamp = Bandcamp
artist-link-soundcloud = SoundCloud
artist-link-youtube = YouTube
song-copyright = © { $notice }
track-row-name = { $title } by { $artists }
album-row-name = { $title } by { $artists }

# tags
tags-edit-title = Edit tags
tags-sheet-song = Song
tags-sheet-album = Album
tags-sheet-details = Details
tags-title = Title
tags-artist = Artist
tags-artists = Artists
tags-add-artist = Add an artist
tags-remove-artist = Remove this artist
tags-track = Track number
tags-track-total = Tracks on release
tags-disc = Disc number
tags-disc-total = Discs in release
tags-album = Album
tags-album-artist = Album artist
tags-album-artists = Album artists
tags-year = Year
tags-genre = Genre
tags-composer = Composer
tags-publisher = Publisher
tags-isrc = ISRC
tags-comment = Comment
tags-keep-dates = Keep file date

# New releases
releases-eyebrow = From artists you follow
releases-checking = Checking { $done } of { $total } artists
releases-filters = Release types
releases-filter-albums = Albums
releases-filter-singles = Singles and EPs
releases-filter-compilations = Compilations
releases-filter-appears-on = Appears on
releases-empty = No releases from the artists you follow in this period.
releases-no-artists = Follow artists to see their new releases here.
releases-filtered = No releases of these types.
releases-not-loaded = New releases could not be loaded.
releases-load-more = Load more
releases-this-week = This week
releases-last-week = Last week
releases-month = { $month ->
    [1] January
    [2] February
    [3] March
    [4] April
    [5] May
    [6] June
    [7] July
    [8] August
    [9] September
    [10] October
    [11] November
   *[12] December
}
releases-month-year = { releases-month } { $year }
releases-unsupported = This service doesn't support New Releases yet.
releases-guest = New Releases is unavailable in guest mode. Without a signed-in account, Musicat can't see which artists you follow.
releases-offline = Reconnect to finish loading new releases.
releases-incomplete = Some artists' releases could not be loaded.

# playlist import progress
playlist-importing = Importing · { $count } of { $total } songs added
playlist-importing-reading = Importing · reading the list
playlist-importing-adding = Importing songs
playlist-importing-paused = Import paused · trying again soon
playlist-importing-short = Importing · { $count } of { $total }
playlist-importing-reading-short = Importing · reading
playlist-importing-paused-short = Import paused
playlist-importing-queued = Waiting for another import to finish
playlist-importing-queued-short = Waiting to import
playlist-importing-stopping = Stopping the import…
playlist-importing-stopping-short = Stopping…
playlist-import-stop = Stop import

# import review
import-review-title = Not added yet
import-review-title-notes = About this import
import-review-count = { $count }
import-review-heading-named =
    { $count ->
        [one] Not added yet, 1 song
       *[other] Not added yet, { $count } songs
    }
import-review-explain =
    { $count ->
        [one] This song isn't in the playlist yet, because Musicat wasn't sure of a match or couldn't add it. Pick a match or skip it.
       *[other] These songs aren't in the playlist yet, because Musicat wasn't sure of a match or couldn't add them. Pick a match or skip them.
    }
import-review-unavailable =
    { $count ->
        [one] 1 song is no longer available
       *[other] { $count } songs are no longer available
    }
import-review-repeats =
    { $count ->
        [one] 1 song appears more than once in the list and was added once
       *[other] { $count } songs appear more than once in the list and were added once
    }
import-stopped-title = Import stopped
import-stopped-added =
    { $added ->
        [0] No songs were added before the import stopped.
        [one] 1 song was added before the import stopped.
       *[other] { $added } songs were added before the import stopped.
    }
import-stopped-left =
    { $left ->
        [one] 1 more song from the list wasn't added yet.
       *[other] { $left } more songs from the list weren't added yet.
    }
import-stopped-continue = Continue import
import-stopped-continuing = Continuing…
import-stopped-dismiss-named = Dismiss the stopped import notice
import-review-entry = { $song }, not added yet
import-review-song = { $title } by { $artists }
import-review-from =
    { $source ->
        [youtube-music] From YouTube Music
        [youtube] From YouTube
        [soundcloud] From SoundCloud
        [spotify] From Spotify
        [apple-music] From Apple Music
        [deezer] From Deezer
        [tidal] From Tidal
       *[file] From your file
    }
import-review-best = Suggested match
import-review-none = No match found
import-review-accept = Accept
import-review-accept-named = Accept { $song }
import-review-find = Find another
import-review-find-named = Find another for { $song }
import-review-find-none = Find a match
import-review-find-none-named = Find a match for { $song }
import-review-skip = Skip
import-review-skip-named = Skip { $song }
import-review-use = Use
import-review-use-named = Use { $song }
import-review-preview = Preview
import-review-preview-named = Preview { $song }
import-review-preview-together = Previews are off while listening together
import-review-stop-preview = Stop preview
import-review-stop-preview-named = Stop the preview of { $song }
import-review-others = Other matches
import-review-possible = Possible matches
import-review-results = Search results
import-review-search = Search
import-review-search-named = Search for { $song }
import-review-retry = Try again
import-review-retry-named = Try again for songs not added
import-review-retrying = Looking again…
import-review-search-hint = Search for the song
import-review-searching = Searching…
import-review-search-empty = Nothing found. Try other words.
import-doubt-version =
    { $version ->
        [live] This may be a live recording
        [session] This may be a session recording
        [acoustic] This may be an acoustic version
        [edit] This may be an edited version
        [alternate] This may be another take
        [remix] This may be a remix
        [demo] This may be a demo
        [instrumental] This may be an instrumental
        [rerecorded] This may be a newer recording
        [cover] This may be another artist's cover
        [karaoke] This may be a karaoke version
        [sped-up] This may be a sped up version
        [slowed] This may be a slowed version
        [nightcore] This may be a nightcore version
        [extended] This may be an extended version
        [acappella] This may be an a cappella version
        [language] This may be sung in another language
        [arranged] This may be a different arrangement
        [reprise] This may be a reprise
        [altered] This may have an effect added
       *[other] This may be a different version
    }
import-doubt-length = The length is different ({ $original } in the original, { $found } here)
import-doubt-clean-only = Only a clean version was found
import-doubt-explicit-only = Only an explicit version was found
import-doubt-video-only = Only a music video was found
import-doubt-soundcloud-only = Only a SoundCloud upload was found
import-doubt-cross-script = The names are written in different scripts
import-doubt-close-second = There's another close match
import-doubt-same-song = Another song in this playlist looks like the same track
import-doubt-artists = The artists are listed differently
import-doubt-extra-artists = One of the two names an extra artist
import-doubt-no-artist = The original doesn't name an artist
import-doubt-near-title = The title is spelled a little differently
import-doubt-qualifier = One title has extra words the other doesn't
import-doubt-unknown-length = The lengths couldn't be compared
import-doubt-other-recording = This may be a different recording of the song
import-doubt-unavailable = This song isn't available anymore
import-doubt-refused = This song couldn't be added to the playlist
import-doubt-full = The playlist was full, so this song didn't fit
