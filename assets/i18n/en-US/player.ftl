# queue panel
queue-title = Queue
queue-history = History
queue-now-playing = Now playing
queue-from = From
queue-from-radio = { $name } radio
queue-next-in-queue = Next in queue
queue-up-next = Up next
queue-reset = Reset
queue-clear = Clear
queue-save = Save as playlist
queue-added-by = Added by { $name }
queue-empty = Your queue is empty
queue-similar = Similar tracks
queue-radio = Autoplay similar tracks
queue-radio-repeat-all = Turn off repeat all to autoplay similar tracks
queue-recommended = Recommended by smart shuffle
queue-return-playing = Back to now playing

# player bar
player-nothing-playing = Nothing playing
player-shuffle = Shuffle
player-shuffle-on = Shuffle on
player-shuffle-smart = Smart shuffle
player-repeat = Repeat
player-repeat-all = Repeat all
player-repeat-one = Repeat one
player-mute = Mute
player-unmute = Unmute
player-previous = Previous track
player-next = Next track
player-previous-station = Previous station
player-next-station = Next station
player-session-held = Waiting for the session to move on from { $name }
player-session-held-unnamed = Waiting for the session to move on
player-fullscreen = Now playing
player-fullscreen-leave = Leave Now playing
player-time-left = -{ $time }
player-time-left-spoken = { $time } left
devices-this-computer = This computer
devices-connecting = Connecting…
devices-jam-host = Host
devices-jam-you = You
devices-jam-remove = Remove
devices-jam-remove-member = Remove { $name }
player-sessions = Listen together
player-devices = Devices
player-devices-and-sessions = Devices and listen together
devices-session-start = Start a session
devices-session-join = Join with a code…
devices-session-join-title = Join a session
devices-session-join-detail = Enter the code a friend shared with you
devices-session-join-confirm = Join
devices-session-code = Invite code
devices-session-code-menu = Show invite code
devices-session-code-title = Your invite code
devices-session-code-detail = Anyone signed in to { $provider } can join with this code
devices-session-code-close = Done
devices-session-copy = Copy code
devices-session-leave = Leave session
devices-session-end = End session
devices-session-reconnecting = Reconnecting…
devices-session-people = { $count ->
    [one] { $count } person in this session
   *[other] { $count } people in this session
    }
fullscreen-artwork = Artwork
fullscreen-panels = Now playing views

# play button
play-pause = Pause
play-stop = Stop
play-resume = Resume
signal-path-codec-alac = ALAC
signal-path-codec-pcm = PCM
signal-path-codec-other = Other codec

# comments
comments-title = Comments
comments-nothing = Play something to read what listeners say about it
comments-unsupported = This song's service keeps no comments
comments-failed = Could not load the comments
comments-empty = Nobody has commented on this song yet
comments-loading = Loading more comments…
comments-row = { $name }: { $text }
comments-row-at = { $name } at { $time }: { $text }
comments-play-from = Play from { $time }
comments-artist = Artist
comments-replies = { $count ->
    [one] { $count } reply
   *[other] { $count } replies
}
comments-replies-show = Show replies
comments-replies-hide = Hide replies
comments-replies-more = More replies
comments-read-more = Read more
comments-loading-replies = Loading replies…
comments-likes = { $count ->
    [one] { $count } like
   *[other] { $count } likes
}
comments-age-minutes = { $count ->
    [one] A minute ago
   *[other] { $count } minutes ago
}
comments-age-hours = { $count ->
    [one] An hour ago
   *[other] { $count } hours ago
}
comments-age-days = { $count ->
    [one] A day ago
   *[other] { $count } days ago
}
comments-age-weeks = { $count ->
    [one] A week ago
   *[other] { $count } weeks ago
}
comments-age-months = { $count ->
    [one] A month ago
   *[other] { $count } months ago
}
comments-age-years = { $count ->
    [one] A year ago
   *[other] { $count } years ago
}

# lyrics
lyrics-title = Lyrics
lyrics-idle = Play something to see its lyrics
lyrics-loading = Looking for lyrics…
lyrics-missing = No lyrics found, sorry!
lyrics-instrumental = This song is instrumental
lyrics-failed = Could not reach the lyrics service
lyrics-follow = Follow the song again
lyrics-copy = Copy lyrics
lyrics-source = Lyrics from { $source }
lyrics-source-local = Lyrics from the local file
lyrics-writers = Written by { $writers }
lyrics-instrumental-break = Instrumental break
lyrics-tune = Lyrics timing
lyrics-timing = Timing
lyrics-timing-earlier = Show lyrics 0.1 seconds earlier
lyrics-timing-later = Show lyrics 0.1 seconds later
lyrics-timing-reset = Reset
lyrics-timing-reset-name = Reset lyrics timing
lyrics-timing-value = { $direction ->
    [later] +{ $ms } ms
    [earlier] −{ $ms } ms
   *[none] 0 ms
}
lyrics-timing-spoken = { $direction ->
    [later] Lyrics appear { $ms } milliseconds later
    [earlier] Lyrics appear { $ms } milliseconds earlier
   *[none] Lyrics appear at their original time
}
lyrics-timing-note = Only affects this song, on this computer.
lyrics-report-open = Report a problem
lyrics-report-title = Report a problem with these lyrics
lyrics-report-question = What's wrong?
lyrics-report-issue-song = They're for a different song
lyrics-report-issue-words = Some words are wrong
lyrics-report-issue-timing = The timing is off
lyrics-report-disclosure = Musicat receives your choice, timing mode, position ({ $position }), adjustment ({ $offset }) and fingerprints of the song, audio and lyrics. No audio or lyrics text is uploaded.
lyrics-report-send = Send report
lyrics-report-cancel = Cancel
lyrics-report-sending = Sending your report…
lyrics-report-sent = Thanks! Your report was sent.
lyrics-report-done = Done
lyrics-report-failed = Your report couldn't be sent. Please try again.
lyrics-report-retry = Try again
lyrics-report-audio-unavailable = Musicat couldn't verify this audio version. If the song is still loading, try again in a moment.

# the audio stream, as volume mixers list it
output-stream-track = Musicat · { $title } - { $artists }
output-stream-title = Musicat · { $title }
