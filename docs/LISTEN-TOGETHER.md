# Listen together

Sign in to Musicat. If your account supports Listen together, open it from the player
bar. Start a session and share the six-digit code, or enter a code to join.

## What listeners share

Starting a session shares what you’re playing. Joining puts your own queue aside.
Everyone can play, pause, seek, skip and queue songs. Each device streams its own audio
from the session’s music provider. If a song is unavailable to you, you wait until
the group moves on.

When you connect, Desktop sends Musicat your display name and any public profile picture.
Other listeners can see these along with the shared songs and playback position.
Desktop shares only public artwork. Local files and radio addresses stay private.

## Your queue and history

Desktop pauses cross-device playback sync during a session. History and scrobbling
continue according to your settings. An edit you make just before leaving can
still reach the group.

When you leave or the session ends, Desktop restores your own queue, paused where
you left off. If you switched providers, you get that provider’s queue. Desktop skips
local files you deleted while listening together. Signing out leaves your queue
saved for the next time you use that account.

## If the connection drops

Desktop tries to reconnect automatically. It checks the shared queue before applying
edits you made while disconnected. Check the queue before repeating an edit you made
just as the connection dropped. It may already have reached the group.

If Desktop cannot rejoin, it restores your queue. Enter the code again to rejoin
an active session. A host can end the session for everyone. Quitting the app instead
passes hosting to another listener when one is available.

## Testing changes

Use two accounts with the same provider. Queue the same song twice, remove one copy
and check that both devices keep the other. Disconnect one device briefly, reconnect,
then leave and check that its own queue returns.

For a [local test](ARCHITECTURE.md#local-development), use a debug build and a test
account. Desktop uses the WebSocket address returned with each ticket. To test
a different destination, set `MUSICAT_LISTEN_TOGETHER_URL` before launch. Use
only a trusted endpoint that accepts the test API’s tickets. Release builds
ignore this override.

See the [session controls](../crates/state/src/listening/mod.rs) and
[queue reconciliation](../crates/state/src/listening/mirror.rs).
