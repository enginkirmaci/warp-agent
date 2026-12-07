# The alert chime lives in the platform kit

_Status: accepted._

The silent-agent alerts — a desktop notice when a chat needs a person or a turn
ends while they are elsewhere — need a chime, and warp-pomodoro already had one:
a bundled PCM WAV, the first of `pw-play`/`paplay`/`aplay` on Unix, `PlaySoundW`
on Windows, `afplay` on macOS, and a percentage-volume rescale of the samples
(`PlaySoundW` has no volume argument at all).

Copying that file into warp-agent was the obvious move and the wrong one. The
suite's rule is that a shape two apps need lives in a kit; a second copy is a
stroke fix that lands in one place or in none. So the player moved to
`warpui-kit-platform::alert` and both apps call it: `alert::play_detached(percent)`
for the fire-and-forget case, `alert::play_at(percent)` when a settings page
wants the error back.

The gate — *should this event make a sound at all* — deliberately stayed out.
warp-pomodoro has no focus gate (its whole point is reaching a person working in
another window) and warp-agent shares the family's `desktop_notify` gate; a bell
bolted onto the player would have forced one of the two to lie about its rules.
The caller decides, and warp-agent decides once: the chime rides the same answer
the desktop copy got, so a bell can never arrive without the notice that
explains it.

The extracted chime sits at `~/.warp/assets/chime.wav`, not in each app's own
folder: it is the same bytes in both, and one copy is what keeps a machine from
growing a new bell per app.

Considered options: each app shipping its own player (the copy the suite keeps
collapsing, and the reason this ADR exists); the OS's own notification sound only
(`notify-send`'s daemon picks it, but Windows WinRT toasts can be silent and a
muted daemon leaves nothing — a chime the app owns is the only level it can
guarantee); and a raw audio backend (`rodio`/`cpal`) instead of shelling out to a
system player, which would add a codec and device graph to every app's build for
one 0.75-second bell.
